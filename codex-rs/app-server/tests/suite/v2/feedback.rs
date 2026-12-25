use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::create_fake_rollout;
use app_test_support::rollout_path;
use codex_app_server_protocol::RequestId;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::time::timeout;

#[tokio::test]
async fn external_feedback_is_rejected_before_connecting_or_collecting_logs() -> Result<()> {
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_uri = format!("http://{}", proxy.local_addr()?);
    let mut app_server = TestAppServer::builder()
        .with_env_overrides(&[
            ("HTTPS_PROXY", Some(proxy_uri.as_str())),
            ("https_proxy", Some(proxy_uri.as_str())),
            ("NO_PROXY", Some("")),
            ("no_proxy", Some("")),
        ])
        .build_initialized()
        .await?;

    for include_logs in [false, true] {
        let request_id = app_server
            .send_raw_request(
                "feedback/upload",
                Some(json!({ "classification": "bug", "includeLogs": include_logs })),
            )
            .await?;
        let error = timeout(
            Duration::from_secs(15),
            app_server.read_stream_until_error_message(RequestId::Integer(request_id)),
        )
        .await??;
        assert_eq!(error.error.code, -32600);
        assert!(
            error
                .error
                .message
                .contains("feedback reporting is unavailable in Lemex")
        );
    }
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn feedback_includes_the_in_memory_guardian_board_only_with_logs() -> Result<()> {
    use serde_json::Value;

    let mut app = TestAppServer::builder()
        .with_args(&[
            "-c",
            "features.guardianv3.enabled=true",
            "-c",
            "features.guardianv3.message_board_in_memory=true",
        ])
        .build_initialized()
        .await?;
    let thread = app.start_thread(Default::default()).await?.thread;
    let output = tempfile::tempdir()?;
    for include_logs in [false, true] {
        let destination = output.path().join(format!("feedback-{include_logs}.zip"));
        let request = app
            .send_raw_request(
                "feedback/save",
                Some(json!({
                    "classification": "bug",
                    "threadId": thread.id,
                    "savePath": destination,
                    "includeLogs": include_logs,
                })),
            )
            .await?;
        let _: Value = app.read_response(request).await?;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(destination)?)?;
        let manifest: Vec<Value> = serde_json::from_reader(archive.by_name("manifest.json")?)?;
        let attachment = manifest
            .iter()
            .find(|item| item["filename"] == "guardian-message-board.json");
        if !include_logs {
            assert!(attachment.is_none());
            continue;
        }
        let attachment = attachment.expect("Guardian board attachment");
        assert_eq!(attachment["contentType"], "application/json");
        let entry = attachment["entry"].as_str().expect("archive path");
        let board: Value = serde_json::from_reader(archive.by_name(entry)?)?;
        assert_eq!(
            board,
            json!({"type": "board", "root_thread_id": thread.id, "shadow": false, "channels": []})
        );
    }
    Ok(())
}

/// Disabling uploads still permits local ZIPs, with invalid paths and collisions leaving existing files intact.
#[tokio::test]
async fn feedback_save_is_local_and_never_overwrites() -> Result<()> {
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_uri = format!("http://{}", proxy.local_addr()?);
    let mut app_server = TestAppServer::builder()
        .with_args(&["-c", "feedback.enabled=false"])
        .with_env_overrides(&[
            ("HTTPS_PROXY", Some(proxy_uri.as_str())),
            ("https_proxy", Some(proxy_uri.as_str())),
            ("NO_PROXY", Some("")),
            ("no_proxy", Some("")),
        ])
        .build_initialized()
        .await?;
    let request = app_server
        .send_raw_request("feedback/upload", Some(json!({ "classification": "bug" })))
        .await?;
    let error = app_server
        .read_stream_until_error_message(RequestId::Integer(request))
        .await?;
    assert_eq!(
        error.error.message,
        "sending feedback is disabled by configuration"
    );

    let directory = tempfile::tempdir()?;
    let saved = directory.path().join("local.zip");
    std::fs::write(&saved, b"existing export")?;
    let foreign = if cfg!(windows) {
        "/tmp/foreign.zip"
    } else {
        r"C:\Users\test\foreign.zip"
    };
    for (path, message) in [
        (json!("relative.zip"), "absolute host path"),
        (json!("~/feedback.zip"), "absolute host path"),
        (json!(foreign), "absolute host path"),
        (json!(&saved), "already exists"),
        (
            json!(directory.path().join("missing/feedback.zip")),
            "failed to save feedback",
        ),
    ] {
        let request = app_server
            .send_raw_request(
                "feedback/save",
                Some(json!({
                    "classification": "bug", "savePath": path,
                })),
            )
            .await?;
        let error = app_server
            .read_stream_until_error_message(RequestId::Integer(request))
            .await?;
        assert!(error.error.message.contains(message), "{error:?}");
    }
    assert_eq!(std::fs::read(&saved)?, b"existing export");
    assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
    std::fs::remove_file(&saved)?;
    let request = app_server
        .send_raw_request(
            "feedback/save",
            Some(json!({
                "classification": "bug", "savePath": saved,
            })),
        )
        .await?;
    let response = app_server
        .read_stream_until_response_message(RequestId::Integer(request))
        .await?;
    assert_eq!(response.result["savedPath"], json!(saved));
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&saved)?)?;
    let report: serde_json::Value = serde_json::from_reader(archive.by_name("report.json")?)?;
    assert_eq!(report["tags"]["classification"], "bug");
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn feedback_save_preserves_selected_rollout_or_fails_without_upload() -> Result<()> {
    use std::io::Read;

    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_uri = format!("http://{}", proxy.local_addr()?);
    let mut app_server = TestAppServer::builder()
        .with_env_overrides(&[
            ("HTTPS_PROXY", Some(proxy_uri.as_str())),
            ("https_proxy", Some(proxy_uri.as_str())),
            ("NO_PROXY", Some("")),
            ("no_proxy", Some("")),
        ])
        .build_initialized()
        .await?;
    let directory = tempfile::tempdir()?;
    let filename = format!(
        "rollout-2026-10-19T12-00-00-{}.jsonl",
        codex_protocol::ThreadId::new()
    );
    let rollout = directory.path().join(&filename);
    let bytes = b"{\"synthetic\":true}\n";
    std::fs::write(&rollout, bytes)?;
    let saved = directory.path().join("selected.zip");
    let request = app_server.send_raw_request("feedback/save", Some(json!({
        "classification": "bug", "includeLogs": true, "extraLogFiles": [rollout], "savePath": saved,
    }))).await?;
    let response = app_server
        .read_stream_until_response_message(RequestId::Integer(request))
        .await?;
    assert_eq!(response.result["savedPath"], json!(saved));
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&saved)?)?;
    let entry = zip
        .file_names()
        .collect::<zip::result::ZipResult<Vec<_>>>()?
        .into_iter()
        .find(|name| name.ends_with(&format!("/{filename}")))
        .expect("selected rollout")
        .to_string();
    let mut actual = Vec::new();
    zip.by_name(&entry)?.read_to_end(&mut actual)?;
    assert_eq!(actual, bytes);
    drop(zip);
    std::fs::remove_file(&rollout)?;
    let missing = directory.path().join("missing.zip");
    let request = app_server.send_raw_request("feedback/save", Some(json!({
        "classification": "bug", "includeLogs": true, "extraLogFiles": [rollout], "savePath": missing,
    }))).await?;
    let error = app_server
        .read_stream_until_error_message(RequestId::Integer(request))
        .await?;
    assert_eq!(error.error.code, -32603);
    assert!(error.error.message.starts_with("failed to save feedback:"));
    assert!(error.error.message.contains("selected attachment"));
    assert!(!missing.exists());
    assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    Ok(())
}

/// Automatic untouched rollouts are omitted; explicit missing and deleted persisted files fail.
#[tokio::test]
async fn feedback_save_handles_rollout_materialization() -> Result<()> {
    use codex_app_server_protocol::ThreadStartParams;
    use std::io::Read;
    let server = app_test_support::create_mock_responses_server_repeating_assistant("Done").await;
    let home = tempfile::tempdir()?;
    app_test_support::MockResponsesConfig::new(&server.uri()).write(home.path())?;
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_uri = format!("http://{}", proxy.local_addr()?);
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_args(&["-c", "feedback.enabled=false"])
        .with_env_overrides(&[
            ("HTTPS_PROXY", Some(proxy_uri.as_str())),
            ("https_proxy", Some(proxy_uri.as_str())),
            ("NO_PROXY", Some("127.0.0.1,localhost")),
            ("no_proxy", Some("127.0.0.1,localhost")),
        ])
        .build_initialized()
        .await?;
    let request = app
        .send_thread_start_request_with_auto_env(ThreadStartParams::default())
        .await?;
    let response = app
        .read_stream_until_response_message(RequestId::Integer(request))
        .await?;
    let thread = response.result["thread"]["id"].as_str().unwrap();
    let rollout = std::path::PathBuf::from(response.result["thread"]["path"].as_str().unwrap());
    assert!(!rollout.exists());
    let output = tempfile::tempdir()?;
    for explicit in [false, true] {
        let destination = output.path().join(format!("fresh-{explicit}.zip"));
        let request = app.send_raw_request("feedback/save", Some(json!({"classification":"bug", "includeLogs":true, "threadId":thread, "extraLogFiles": if explicit { vec![&rollout] } else { vec![] }, "savePath":destination}))).await?;
        if explicit {
            let error = app
                .read_stream_until_error_message(RequestId::Integer(request))
                .await?;
            assert!(error.error.message.contains("selected attachment"));
            assert!(!destination.exists());
        } else {
            app.read_stream_until_response_message(RequestId::Integer(request))
                .await?;
            let mut zip = zip::ZipArchive::new(std::fs::File::open(destination)?)?;
            let names = zip
                .file_names()
                .collect::<zip::result::ZipResult<Vec<_>>>()?
                .into_iter()
                .map(std::borrow::Cow::into_owned)
                .collect::<Vec<_>>();
            assert!(
                !names
                    .iter()
                    .any(|name| name.ends_with(".jsonl") || name.ends_with("rollouts.tar.gz"))
            );
            let index_name = names
                .iter()
                .find(|name| name.ends_with("feedback-thread-index.json"))
                .expect("thread index");
            let index: serde_json::Value = serde_json::from_reader(zip.by_name(index_name)?)?;
            assert_eq!(
                index["threads"][0]["rollout_filename"],
                serde_json::Value::Null
            );
            assert_eq!(index["rollout_archive_filename"], serde_json::Value::Null);
        }
    }
    assert!(!rollout.exists(), "saving must not materialize the rollout");
    let request = app
        .send_raw_request(
            "turn/start",
            Some(json!({"threadId":thread,"input":[{"type":"text","text":"hello"}]})),
        )
        .await?;
    app.read_stream_until_response_message(RequestId::Integer(request))
        .await?;
    app.read_stream_until_notification_message("turn/completed")
        .await?;
    assert!(rollout.exists());
    let expected = std::fs::read(&rollout)?;
    let saved = output.path().join("materialized.zip");
    let request = app.send_raw_request("feedback/save", Some(json!({"classification":"bug", "includeLogs":true, "threadId":thread, "savePath":saved}))).await?;
    app.read_stream_until_response_message(RequestId::Integer(request))
        .await?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(saved)?)?;
    let suffix = format!("/{}", rollout.file_name().unwrap().to_string_lossy());
    let entry = zip
        .file_names()
        .collect::<zip::result::ZipResult<Vec<_>>>()?
        .into_iter()
        .find(|name| name.ends_with(&suffix))
        .unwrap()
        .into_owned();
    let mut actual = Vec::new();
    zip.by_name(&entry)?.read_to_end(&mut actual)?;
    assert_eq!(actual, expected);
    std::fs::remove_file(&rollout)?;
    let failed = output.path().join("deleted.zip");
    let request = app.send_raw_request("feedback/save", Some(json!({"classification":"bug", "includeLogs":true, "threadId":thread, "savePath":failed}))).await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(request))
        .await?;
    assert!(error.error.message.contains("selected attachment"));
    assert!(!failed.exists());
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn feedback_save_bundles_explicit_rollout_images_without_automatic_logs() -> Result<()> {
    use std::io::Read;
    use std::path::Path;

    let home = TempDir::new()?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(Duration::from_secs(/*secs*/ 60))
        .await?;
    let timestamp = "2026-07-24T00-00-00";
    let thread_id = create_fake_rollout(
        home.path(),
        timestamp,
        "2026-07-24T00:00:00Z",
        "explicit feedback attachment",
        /*model_provider*/ None,
        /*git_info*/ None,
    )?;
    let rollout = rollout_path(home.path(), timestamp, &thread_id);
    let owner = codex_rollout::rollout_image_owner(&rollout).await?;
    let mut image_line = codex_rollout::decode_rollout_line(json!({
        "timestamp": "2026-07-24T00:00:01Z", "type": "response_item",
        "payload": {"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/png;base64,aW1hZ2U="}
        ]}
    }))?;
    codex_rollout::externalize_rollout_images(
        home.path(),
        owner,
        std::slice::from_mut(&mut image_line.item),
    )
    .await?;
    writeln!(
        std::fs::OpenOptions::new().append(true).open(&rollout)?,
        "{}",
        codex_rollout::encode_rollout_line(&image_line)?
    )?;
    let persisted = std::fs::read(&rollout)?;
    let binary = home.path().join("explicit-feedback.bin");
    std::fs::write(&binary, [0xff, 0x00, 0x80])?;

    let mut save =
        async |name: &str| -> Result<std::collections::BTreeMap<std::ffi::OsString, Vec<u8>>> {
            let path = home.path().join(name);
            let request = app_server
                .send_raw_request(
                    "feedback/save",
                    Some(json!({
                        "classification": "bug", "includeLogs": false,
                        "extraLogFiles": [binary, rollout], "savePath": path,
                    })),
                )
                .await?;
            app_server
                .read_stream_until_response_message(RequestId::Integer(request))
                .await?;
            let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
            let mut files = std::collections::BTreeMap::new();
            for index in 0..zip.len() {
                let mut entry = zip.by_index(index)?;
                let name = Path::new(entry.name()?.as_ref())
                    .file_name()
                    .unwrap()
                    .to_owned();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                files.insert(name, bytes);
            }
            Ok(files)
        };
    let files = save("feedback.zip").await?;
    assert_eq!(files[rollout.file_name().unwrap()], persisted);
    assert_eq!(files[binary.file_name().unwrap()], [0xff, 0x00, 0x80]);
    let db_file = home.path().join("export.sqlite");
    let images = std::ffi::OsStr::new(codex_feedback::ROLLOUT_IMAGES_FILENAME);
    std::fs::write(&db_file, &files[images])?;
    let db = codex_state::rollout_images::standalone_config(home.path())?
        .open_read_only_pool(&db_file, /*busy_timeout*/ None)
        .await?;
    let payload: Vec<u8> = sqlx::query_scalar("SELECT bytes FROM images JOIN image_owners USING(digest) WHERE thread_id = ? AND session_id = ?")
        .bind(owner.thread_id.to_string()).bind(owner.session_id.to_string()).fetch_one(&db).await?;
    assert_eq!(payload, b"image");
    db.close().await;

    std::fs::rename(
        codex_rollout::image_db_path(home.path()),
        home.path().join("missing-images"),
    )?;
    let files = save("incomplete.zip").await?;
    assert_eq!(files[rollout.file_name().unwrap()], persisted);
    assert!(!files.contains_key(images));
    let note = &files[std::ffi::OsStr::new(codex_feedback::ROLLOUT_IMAGE_OMISSIONS_FILENAME)];
    assert!(std::str::from_utf8(note)?.contains(rollout.file_name().unwrap().to_str().unwrap()));
    Ok(())
}
