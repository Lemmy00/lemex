#![cfg(test)]

//! Verify local voice calls use the selected auth mode and retain their credential lifecycle.

use super::Client;
use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigBuilder;
use anyhow::Context;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use base64::Engine;
use codex_app_server_protocol::Thread;
use codex_config::LoaderOverrides;
use codex_config::config_toml::RealtimeWsMode;
use codex_features::Feature;
use codex_features::RuntimeAuthMode;
use codex_http_client::DestinationPolicy;
use codex_http_client::NetworkPolicyController;
use codex_login::AuthCredentialsStoreMode;
use codex_login::login_with_api_key;
use codex_protocol::config_types::ForcedLoginMethod;
use codex_protocol::config_types::ModelProviderAuthInfo;
use core_test_support::runtime_auth::PROBE_SERVER;
use core_test_support::runtime_auth::run_harness_through_proxy_with_env;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path;

const KEY_A: &str = "test-realtime-key-a";
const KEY_B: &str = "test-realtime-key-b";

fn sign_in(config: &Config, key: &str) -> Result<()> {
    write_chatgpt_auth(
        config.codex_home.as_path(),
        ChatGptAuthFixture::new(key)
            .account_id(key)
            .chatgpt_account_id(key)
            .chatgpt_user_id(key),
        config.cli_auth_credentials_store_mode,
    )
}

async fn create_call(client: &Client, config: &Config) -> Result<()> {
    let thread: Thread = serde_json::from_value(json!({
        "id": "00000000-0000-0000-0000-000000000014",
        "sessionId": "00000000-0000-0000-0000-000000000014",
        "preview": "", "ephemeral": true, "modelProvider": "openai",
        "createdAt": 0, "updatedAt": 0, "status": {"type": "idle"},
        "cwd": config.cwd, "cliVersion": "test", "source": "cli", "turns": [],
    }))?;
    let call = client
        .create(
            config,
            super::CallBackend::Local,
            &thread,
            "offer-sdp".to_string(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    assert_eq!(
        (call.call_id, String::from(call.answer_sdp)),
        ("rtc_tui".to_string(), "answer-sdp".to_string()),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_calls_share_runtime_and_follow_auth_changes() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let modes = [RuntimeAuthMode::DualHeader, RuntimeAuthMode::AssertionOnly];
    if let Ok(server) = std::env::var(PROBE_SERVER) {
        for mode in modes {
            let home = tempfile::tempdir()?;
            let mut config = ConfigBuilder::default()
                .codex_home(home.path().to_path_buf())
                .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
                .build()
                .await?;
            config.model_provider_id = "openai".into();
            config.model_provider =
                codex_model_provider_info::ModelProviderInfo::create_openai_provider(None);
            config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
            config.realtime.session_type = RealtimeWsMode::Conversational;
            config.runtime_auth_mode = mode;
            config
                .features
                .set_enabled(Feature::RuntimeAgentInstances, /*enabled*/ false)?;
            let controller = NetworkPolicyController::default();
            let policy = controller.policy();
            config.application_network_policy = policy.clone();
            sign_in(&config, KEY_A)?;
            assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
            let destination = "https://chatgpt.com/backend-api/codex/realtime/calls".parse()?;
            let account_a_permit = policy.acquire(&destination)?;
            let client = Client::default();
            create_call(&client, &config).await?;

            config.features.enable(Feature::RuntimeAgentInstances)?;
            tokio::try_join!(create_call(&client, &config), create_call(&client, &config))?;
            sign_in(&config, KEY_B)?;
            // The application owner refreshes the managed policy before starting the call.
            policy.invalidate();
            assert!(account_a_permit.check().is_err());
            assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
            let account_b_permit = policy.acquire(&destination)?;
            create_call(&client, &config).await?;
            account_b_permit.check()?;

            config
                .features
                .set_enabled(Feature::RuntimeAgentInstances, /*enabled*/ false)?;
            create_call(&client, &config).await?;
            config.features.enable(Feature::RuntimeAgentInstances)?;
            config.experimental_realtime_webrtc_call_base_url = Some(format!("{server}/v1"));
            create_call(&client, &config).await?;

            config.forced_login_method = Some(ForcedLoginMethod::Api);
            assert!(create_call(&client, &config).await.is_err());
        }
        return Ok(());
    }

    let server = MockServer::start().await;
    for (key, runtime) in [(KEY_A, "runtime-a"), (KEY_B, "runtime-b")] {
        Mock::given(method("POST"))
            .and(path("/agent/register"))
            .and(body_partial_json(
                json!({"actor_auth": {"credential": key}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "runtime_agent_instance_id": runtime, "agent_host_id": "host-tui",
                "actor": {"kind": "chatgpt", "user_id": key, "account_id": key},
            })))
            .expect(2)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/realtime/calls"))
        .respond_with(|request: &wiremock::Request| {
            if !request.headers.contains_key("authorization") {
                return ResponseTemplate::new(401);
            }
            ResponseTemplate::new(201)
                .insert_header("location", "/realtime/calls/rtc_tui")
                .set_body_string("answer-sdp")
        })
        .mount(&server)
        .await;
    run_harness_through_proxy_with_env(
        &server,
        "realtime_call::tests::local_calls_share_runtime_and_follow_auth_changes",
        /*realtime_target*/ None,
        &[
            ("LEMEX_API_KEY", None),
            ("OPENAI_API_KEY", None),
            ("LEMEX_ACCESS_TOKEN", None),
        ],
    )
    .await?;
    server.verify().await;
    let requests = server
        .received_requests()
        .await
        .context("captured requests")?;
    let calls = requests
        .iter()
        .filter(|request| request.url.path() == "/backend-api/codex/realtime/calls")
        .collect::<Vec<_>>();
    for request in &calls {
        if !request.headers.contains_key("authorization") {
            assert!(!request.headers.contains_key("x-openai-agent-assertion"));
        }
    }
    let calls = calls
        .into_iter()
        .filter(|request| request.headers.contains_key("authorization"))
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 12);
    let mut proofs = BTreeSet::new();
    for (mode, calls) in modes.into_iter().zip(calls.as_chunks::<6>().0) {
        for (index, request) in calls.iter().enumerate() {
            let key = if index < 3 { KEY_A } else { KEY_B };
            let authorization = request.headers["authorization"].to_str()?;
            if matches!(index, 0 | 4) {
                assert_eq!(authorization, format!("Bearer {key}"));
                assert!(!request.headers.contains_key("x-openai-agent-assertion"));
                continue;
            }
            let proof = match mode {
                RuntimeAuthMode::DualHeader => {
                    assert_eq!(authorization, format!("Bearer {key}"));
                    request.headers["x-openai-agent-assertion"].to_str()?
                }
                RuntimeAuthMode::AssertionOnly => {
                    assert!(!request.headers.contains_key("x-openai-agent-assertion"));
                    authorization
                        .strip_prefix("AgentAssertion ")
                        .context("runtime auth")?
                }
            };
            assert!(
                proofs.insert(proof.to_string()),
                "each call needs a fresh assertion"
            );
            let payload = proof
                .strip_prefix("1.")
                .context("assertion version")?
                .split('.')
                .nth(1)
                .context("assertion payload")?;
            let claims: Value = serde_json::from_slice(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload)?,
            )?;
            assert_eq!(
                claims["runtime_agent_instance"],
                if index < 3 { "runtime-a" } else { "runtime-b" },
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn configured_api_voice_uses_only_its_provider_endpoint_and_key() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/voice-provider/v1/live"))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer {KEY_B}"),
        ))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("location", "/realtime/calls/rtc_tui")
                .set_body_string("answer-sdp"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let home = tempfile::tempdir()?;
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
    config.realtime.session_type = RealtimeWsMode::Conversational;
    config
        .features
        .set_enabled(Feature::RuntimeAgentInstances, false)?;
    // The local saved RCP key must not replace a configured provider's explicit key.
    login_with_api_key(
        config.codex_home.as_path(),
        KEY_A,
        config.cli_auth_credentials_store_mode,
        config.auth_keyring_backend_kind(),
    )?;
    config.model_provider_id = "voice-test-provider".into();
    config.model_provider = codex_model_provider_info::ModelProviderInfo {
        name: "Voice test provider".into(),
        base_url: Some(format!("{}/voice-provider/v1", server.uri())),
        experimental_bearer_token: Some(KEY_B.into()),
        request_max_retries: Some(0),
        ..Default::default()
    };
    create_call(&Client::default(), &config).await?;
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn configured_api_voice_requires_its_own_credentials() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
    config.realtime.session_type = RealtimeWsMode::Conversational;
    config
        .features
        .set_enabled(Feature::RuntimeAgentInstances, false)?;
    login_with_api_key(
        config.codex_home.as_path(),
        KEY_A,
        config.cli_auth_credentials_store_mode,
        config.auth_keyring_backend_kind(),
    )?;
    config.model_provider_id = "isolated-voice-provider".into();
    config.model_provider = codex_model_provider_info::ModelProviderInfo {
        name: "Isolated voice provider".into(),
        base_url: Some(format!("{}/v1", server.uri())),
        env_key: Some("LEMEX_TEST_ABSENT_VOICE_PROVIDER_KEY".into()),
        request_max_retries: Some(0),
        ..Default::default()
    };
    assert!(create_call(&Client::default(), &config).await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
    Ok(())
}
