#![cfg(test)]

use super::*;
use crate::app_server_session::ThreadParamsMode;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::ChannelClient;
use codex_app_server_client::ChannelOperation;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn rc_requests_durable_changes_and_manual_pairing() {
    let (client, mut commands, _events) = ChannelClient::channel(/*capacity*/ 3);
    let session = AppServerSession::new(
        BackendId::new(),
        AppServerClient::Channel(client),
        ThreadParamsMode::Cloud,
    );
    for action in [Action::Enable, Action::Disable, Action::AddDevice] {
        let request = run(session.request_view(), action);
        let check = async {
            let command = commands.recv().await.unwrap();
            let ChannelOperation::Request(request) = command.operation else {
                panic!("expected request")
            };
            assert!(matches!(
                (action, *request),
                (
                    Action::Enable,
                    ClientRequest::RemoteControlEnable { params: None, .. }
                ) | (
                    Action::Disable,
                    ClientRequest::RemoteControlDisable { params: None, .. }
                ) | (
                    Action::AddDevice,
                    ClientRequest::RemoteControlPairingStart {
                        params: RemoteControlPairingStartParams { manual_code: true },
                        ..
                    }
                )
            ));
            drop(command.response);
        };
        tokio::join!(request, check);
    }
}

#[tokio::test]
async fn rc_menu_snapshot() {
    let (mut chat, _, _, _) = make_chatwidget_manual_with_sender().await;
    let mut views = Vec::new();
    for state in [
        None,
        Some((RemoteControlConnectionStatus::Disabled, Some(false))),
        Some((RemoteControlConnectionStatus::Connected, Some(true))),
        Some((RemoteControlConnectionStatus::Disabled, Some(true))),
    ] {
        chat.show_selection_view(menu(
            state.map(|(status, saved)| (crate::backend_id::BackendId::new(), status, saved)),
            "Remote control requires the local background server",
        ));
        views.push(render_bottom_popup(&chat, /*width*/ 80));
    }
    assert_eq!(
        format!("{:?}", Outcome::Pairing("ABCD-EFGH".into())),
        "Pairing([redacted])"
    );
    chat.show_selection_view(pairing("ABCD-EFGH".into()));
    views.push(render_bottom_popup(&chat, /*width*/ 80));
    chat.show_selection_view(menu(/*connection*/ None, ADMIN_UPDATE_GUIDANCE));
    views.push(render_bottom_popup(&chat, /*width*/ 80));
    insta::assert_snapshot!("rc_menu", views.join("\n\n"));
}

#[tokio::test(start_paused = true)]
async fn stalled_mutation_reports_unknown_outcome() {
    let result = bounded(Action::Disable, std::future::pending()).await;
    assert_matches::assert_matches!(result, Outcome::Error(message) if message.contains("outcome is unknown"));
}
