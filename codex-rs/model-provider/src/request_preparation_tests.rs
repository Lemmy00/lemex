use super::adapt_responses_input;
use super::prepare_provider_request;
use crate::create_model_provider;
use crate::provider_uses_first_party_auth_path;
use base64::Engine;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn only_rcp_kimi_uses_system_messages_for_instructions() {
    let prompt = json!([
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Instructions"}]},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]},
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Update"}]}
    ]);
    let kimi = "moonshotai/Kimi-K3.1-Pro";
    let rcp = ModelProviderInfo::create_rcp_provider(/*base_url*/ None);
    let other = ModelProviderInfo::default();
    for (provider, model, expected_role) in [
        (&rcp, kimi, "system"),
        (&rcp, "moonshotai/Kimi-K3.1-Pro-mxfp4", "system"),
        (&other, kimi, "developer"),
        (&rcp, "Qwen/Qwen3.8-27B", "developer"),
    ] {
        let mut input: Vec<ResponseItem> = serde_json::from_value(prompt.clone()).unwrap();
        adapt_responses_input(provider, model, &mut input);
        let mut expected = prompt.clone();
        expected[0]["role"] = json!(expected_role);
        expected[2]["role"] = json!(expected_role);
        assert_eq!(serde_json::to_value(input).unwrap(), expected, "{model}");
    }
}

#[tokio::test]
async fn explicit_provider_token_survives_a_workspace_switch_during_setup() {
    let home = TempDir::new().unwrap();
    let claims = json!({"https://api.openai.com/auth": {"chatgpt_user_id": "user-a"}});
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    let token = format!("header.{payload}.signature");
    let initial = CodexAuth::from_external_chatgpt_tokens(
        &token,
        "workspace-a",
        /*chatgpt_plan_type*/ None,
    )
    .unwrap();
    let manager = AuthManager::from_auth_for_testing_with_home(initial, home.path().to_path_buf());
    let mut info = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
    info.experimental_bearer_token = Some("provider-token".into());
    let provider = create_model_provider(info, Some(manager.clone()));

    let mut attempts = 0;
    let resolved = prepare_provider_request(
        provider.as_ref(),
        provider_uses_first_party_auth_path(provider.info()),
        |_| {
            attempts += 1;
            async {
                let (_, resolved) = provider.request_provider_and_auth(/*scope*/ None).await?;
                codex_login::auth::login_with_chatgpt_auth_tokens(
                    home.path(),
                    &token,
                    "workspace-b",
                    /*chatgpt_plan_type*/ None,
                )?;
                manager.reload().await;
                Ok(resolved)
            }
        },
    )
    .await
    .unwrap();

    assert_eq!(
        manager.auth_cached().unwrap().get_account_id().as_deref(),
        Some("workspace-b")
    );
    assert_eq!(attempts, 1);
    let mut headers = http::HeaderMap::new();
    resolved.auth.add_auth_headers(&mut headers).unwrap();
    assert_eq!(
        resolved.credential.as_ref().and_then(CodexAuth::api_key),
        Some("provider-token")
    );
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer provider-token"
    );
}

/// Use a fresh process for each environment so other provider tests cannot observe our key.
#[tokio::test]
async fn saved_rcp_auth_is_scoped_and_explicit_keys_take_precedence() {
    const CHILD: &str = "LEMEX_TEST_RCP_AUTH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for env_key in [None, Some("rcp-environment-test-key")] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact",
                "request_preparation_tests::saved_rcp_auth_is_scoped_and_explicit_keys_take_precedence",
                "--nocapture",
            ]).env(CHILD, "1").env_remove("LEMEX_API_KEY");
            if let Some(key) = env_key {
                command.env("LEMEX_API_KEY", key);
            }
            let result = command.output().unwrap();
            assert!(
                result.status.success(),
                "isolated provider regression failed: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return;
    }
    let home = TempDir::new().unwrap();
    let saved = CodexAuth::from_api_key("saved-rcp-test-key");
    let manager =
        AuthManager::from_auth_for_testing_with_home(saved.clone(), home.path().to_path_buf());
    let info = ModelProviderInfo::create_rcp_provider(None);
    let provider = create_model_provider(info.clone(), Some(manager.clone()));
    let (_, resolved) = provider.request_provider_and_auth(None).await.unwrap();
    let mut headers = http::HeaderMap::new();
    resolved.auth.add_auth_headers(&mut headers).unwrap();
    let expected = std::env::var("LEMEX_API_KEY").unwrap_or("saved-rcp-test-key".into());
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        format!("Bearer {expected}")
    );

    let mut explicit = info.clone();
    explicit.env_key = None;
    explicit.experimental_bearer_token = Some("explicit-provider-test-key".into());
    let provider = create_model_provider(explicit.clone(), Some(manager.clone()));
    let (_, resolved) = provider.request_provider_and_auth(None).await.unwrap();
    let mut headers = http::HeaderMap::new();
    resolved.auth.add_auth_headers(&mut headers).unwrap();
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer explicit-provider-test-key"
    );
    let rotated = CodexAuth::from_api_key("another-saved-test-key");
    assert_eq!(
        crate::models_identity::identity(&explicit, Some(&saved)).unwrap(),
        crate::models_identity::identity(&explicit, Some(&rotated)).unwrap()
    );

    if std::env::var_os("LEMEX_API_KEY").is_none() {
        assert_ne!(
            crate::models_identity::identity(&info, Some(&saved)).unwrap(),
            crate::models_identity::identity(&info, Some(&rotated)).unwrap()
        );
        for mut isolated in [info.clone(), ModelProviderInfo::default()] {
            isolated.env_key = Some("LEMEX_TEST_ABSENT_CUSTOM_PROVIDER_KEY".into());
            let provider = create_model_provider(isolated, Some(manager.clone()));
            assert!(provider.request_provider_and_auth(None).await.is_err());
        }
        let mut catalog = info;
        catalog.model_catalog_url = Some("https://catalog.example.invalid/models".into());
        let provider = create_model_provider(catalog, Some(manager));
        assert!(provider.request_provider_and_auth(None).await.is_err());
    }
}
