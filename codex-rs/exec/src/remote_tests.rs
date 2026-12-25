#![cfg(test)]

use super::*;
use codex_app_server_client::ChannelClient;
use codex_app_server_client::ChannelOperation;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn remote_exec_only_replaces_output_after_recovering_the_completed_turn() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("last-message");
    for (history_available, rejection) in [
        (true, None),
        (false, None),
        (false, Some(-32602)),
        (false, Some(-32000)),
    ] {
        std::fs::write(&path, "previous output")?;
        let input = vec![codex_app_server_protocol::UserInput::Text {
            text: "Say hello".into(),
            text_elements: Vec::new(),
        }];
        let turn = PreparedTurn {
            session_id: None,
            input: input.clone(),
            processor: Box::new(EventProcessorWithJsonOutput::new(Some(path.clone()))),
            bound_output: Some(codex_exec_server::BoundOutput::open(&path)?),
        };
        let (client, mut commands, events) = ChannelClient::channel(/*capacity*/ 1);
        let worker = async {
            let start = commands.recv().await.unwrap();
            let ChannelOperation::Request(request) = start.operation else {
                panic!("expected remote thread start");
            };
            let ClientRequest::ThreadStart { params, .. } = *request else {
                panic!("expected thread/start");
            };
            assert_eq!(
                params,
                ThreadStartParams {
                    model: Some("chosen".into()),
                    ..Default::default()
                }
            );
            start.response.send(Ok(Ok(json!({
            "thread": {
                "id": "thread", "sessionId": "thread", "preview": "", "ephemeral": false,
                "modelProvider": "openai", "createdAt": 0, "updatedAt": 0, "historyMode": "paginated",
                "status": {"type": "idle"}, "cwd": "/workspace", "cliVersion": "",
                "source": "cli", "turns": [],
            },
            "model": "chosen", "modelProvider": "openai", "cwd": "/workspace",
            "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "readOnly"},
        })))).unwrap();

            let command = commands.recv().await.unwrap();
            let ChannelOperation::Request(request) = command.operation else {
                panic!("expected request");
            };
            let ClientRequest::TurnStart { params, .. } = *request else {
                panic!("expected start-if-idle turn");
            };
            assert_eq!(
                params,
                TurnStartParams {
                    thread_id: "thread".into(),
                    model: Some("chosen".into()),
                    input,
                    turn_trigger: Some("exec".into()),
                    ..Default::default()
                }
            );
            if let Some(code) = rejection {
                command
                    .response
                    .send(Ok(Err(codex_app_server_protocol::JSONRPCErrorError {
                        code,
                        message: "request failed".into(),
                        data: None,
                    })))
                    .unwrap();
                return;
            }
            let mut turn =
                json!({"id":"turn","items":[],"itemsView":"notLoaded","status":"inProgress"});
            command.response.send(Ok(Ok(json!({"turn":turn})))).unwrap();
            turn["status"] = json!("completed");
            let notification = serde_json::from_value(json!({
                "method": "turn/completed",
                "params": {"threadId":"thread", "turn":turn},
            }))
            .unwrap();
            events
                .send(AppServerEvent::ServerNotification(Box::new(notification)))
                .unwrap();

            let history = commands.recv().await.unwrap();
            assert!(
                matches!(history.operation, ChannelOperation::Request(request) if matches!(*request, ClientRequest::ThreadItemsList { .. }))
            );
            if !history_available {
                history
                    .response
                    .send(Err(std::io::Error::other("history unavailable")))
                    .unwrap();
                return;
            }
            history.response.send(Ok(Ok(json!({
            "data":[{"turnId":"turn","item":{"type":"agentMessage","id":"item","text":"Hello!"}}]
        })))).unwrap();
            let unsubscribe = commands.recv().await.unwrap();
            assert!(
                matches!(unsubscribe.operation, ChannelOperation::Request(request) if matches!(*request, ClientRequest::ThreadUnsubscribe { .. }))
            );
            unsubscribe
                .response
                .send(Ok(Ok(json!({"status":"unsubscribed"}))))
                .unwrap();
            let shutdown = commands.recv().await.unwrap();
            assert!(matches!(shutdown.operation, ChannelOperation::Shutdown));
            shutdown.response.send(Ok(Ok(json!({})))).unwrap();
        };
        let (_, result) = tokio::join!(
            worker,
            run_turn(
                AppServerClient::Channel(client),
                turn,
                Some("chosen".into()),
                /*effort*/ None,
            )
        );
        let output = std::fs::read_to_string(&path)?;
        if let Some(code) = rejection {
            let error = result.unwrap_err().to_string();
            assert_eq!(error.contains("Check remote thread"), code == -32000);
            assert_eq!(output, "previous output");
        } else if history_available {
            result?;
            assert_eq!(output, "Hello!");
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("history unavailable")
            );
            assert_eq!(output, "previous output");
        }
    }
    Ok(())
}
