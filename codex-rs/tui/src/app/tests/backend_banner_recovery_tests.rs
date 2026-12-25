use super::*;
use crate::app::rate_limit_refresh::RateLimitReadStatus;
use crate::app::rate_limit_refresh::RateLimitRefreshOutcome;
use codex_app_server_protocol::GetAccountRateLimitsResponse;
use codex_app_server_protocol::SpendControlUnit;
use pretty_assertions::assert_eq;
use serde_json::json;

fn response_with_banner() -> GetAccountRateLimitsResponse {
    serde_json::from_value(json!({
        "accountId":"workspace-a", "rateLimitUpsell":{
            "banner_type":"selected_model_limit", "model_slug":"test-model-a", "presentation":"inline",
            "title":"Selected model usage exhausted", "description":"Switch to another model or contact your owner.",
            "ctas":[{"action":"notify_owner","label":"Notify owner"}]
        },
        "rateLimits":{}, "rateLimitsByLimitId":null,"rateLimitResetCredits":null
    })).unwrap()
}

#[test]
fn backend_banner_recovery_follows_rolling_invalidation_without_another_error() {
    let mut refresh = crate::app::rate_limit_refresh::RateLimitRefreshState::default();
    let mut epoch = 0;
    let first = refresh
        .start(RateLimitRefreshOrigin::Recovery, &mut epoch)
        .unwrap();
    epoch += 1;
    assert_eq!(
        refresh.finish(first.0, first.1, epoch, RateLimitReadStatus::Succeeded),
        RateLimitRefreshOutcome::RefreshRecovery
    );
}

#[tokio::test]
async fn backend_banner_rolling_only_recovery_holds_new_input() -> Result<()> {
    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let mut session = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.configure_test_thread(ThreadId::new());
    set_chatgpt_auth(&mut app.chat_widget);
    app.chat_widget.set_model("test-model-a");
    let mut rolling = response_with_banner().rate_limits;
    rolling.spend_control_reached = Some(true);
    app.handle_app_server_event(
        &session,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::AccountRateLimitsUpdated(
                codex_app_server_protocol::AccountRateLimitsUpdatedNotification {
                    rate_limits: rolling,
                },
            ),
        )),
    )
    .await;
    app.chat_widget.apply_external_edit("follow-up".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["follow-up"]
    );
    assert!(
        !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
    );
    app.handle_event(
        &mut tui,
        &mut session,
        AppEvent::RateLimitsLoaded {
            request_id: 1,
            origin: RateLimitRefreshOrigin::Recovery,
            hard_stop_generation: app.rate_limit_hard_stop_generation,
            source: RateLimitSource::Account,
            result: Ok(response_with_banner()),
        },
    )
    .await?;
    assert!(
        matches!(next_user_turn_op(&mut ops), Op::UserTurn { items, .. }
        if items == vec![UserInput::Text { text: "follow-up".into(), text_elements: Vec::new() }])
    );
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn backend_banner_account_changes_invalidate_pending_recovery() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut session = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.set_model("test-model-a");
    let current = response_with_banner();
    app.chat_widget.update_backend_banner(&current);
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 90)
            .contains("Selected model usage exhausted")
    );
    let pending = app
        .rate_limit_refresh_state
        .start(
            RateLimitRefreshOrigin::Recovery,
            &mut app.rate_limit_hard_stop_generation,
        )
        .unwrap();
    app.handle_app_server_event(
        &session,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::AccountUpdated(
                codex_app_server_protocol::AccountUpdatedNotification {
                    reason: None,
                    auth_mode: None,
                    plan_type: None,
                },
            ),
        )),
    )
    .await;
    app.handle_event(
        &mut tui,
        &mut session,
        AppEvent::RateLimitsLoaded {
            request_id: pending.0,
            origin: RateLimitRefreshOrigin::Recovery,
            hard_stop_generation: pending.1,
            source: RateLimitSource::Account,
            result: Ok(current),
        },
    )
    .await?;
    assert!(
        !render_bottom_popup(&app.chat_widget, /*width*/ 90)
            .contains("Selected model usage exhausted")
    );
    assert!(
        app.rate_limit_refresh_state
            .start(
                RateLimitRefreshOrigin::Recovery,
                &mut app.rate_limit_hard_stop_generation
            )
            .is_some()
    );
    session.shutdown().await?;
    Ok(())
}

#[test]
fn backend_banner_recovery_coalesces_until_newer_epoch_can_be_read() {
    let mut refresh = crate::app::rate_limit_refresh::RateLimitRefreshState::default();
    let mut epoch = 0;
    let first = refresh
        .start(RateLimitRefreshOrigin::Recovery, &mut epoch)
        .unwrap();
    epoch += 1; // A newer rolling hard stop makes the in-flight response obsolete.
    for _ in 0..10 {
        assert_eq!(
            refresh.start(RateLimitRefreshOrigin::Recovery, &mut epoch),
            None
        );
    }
    assert_eq!(
        refresh.finish(first.0, first.1, epoch, RateLimitReadStatus::Succeeded),
        RateLimitRefreshOutcome::RefreshRecovery
    );
    let next = refresh
        .start(RateLimitRefreshOrigin::Recovery, &mut epoch)
        .unwrap();
    assert_eq!(
        refresh.finish(next.0, next.1, epoch, RateLimitReadStatus::Succeeded),
        RateLimitRefreshOutcome::Apply
    );
}

pub(super) fn mock_account_usage(used: u32) -> Mock {
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "account_id": "workspace-a", "user_id": "user-a", "plan_type": "plus",
            "rate_limit": {"allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": used, "limit_window_seconds": 18000,
                    "reset_after_seconds": 1800, "reset_at": 2000000000}},
            "rate_limit_reset_credits": {"available_count": 1}
        })))
}

pub(super) async fn next_rate_limits_loaded(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<AppEvent> {
    Ok(
        tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 10), async {
            loop {
                let event = events.recv().await.expect("app event channel");
                if matches!(event, AppEvent::RateLimitsLoaded { .. }) {
                    break event;
                }
            }
        })
        .await?,
    )
}

use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
