//! Exercises daemon compatibility recovery through real TUI startup.

use super::focus_palette::PtyCodex;
use super::focus_palette::write_test_config_with_bundled_models;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;

#[test]
fn default_and_feature_overridden_launches_do_not_discover_existing_daemons() -> Result<()> {
    for scenario in ["default", "explicit", "host policy"] {
        let cwd = codex_utils_cargo_bin::repo_root()?;
        let home = tempfile::tempdir_in("/tmp")?;
        write_test_config_with_bundled_models(home.path(), &cwd)?;
        let config_path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&config_path)?.replace(
            "model_provider = \"openai\"",
            "model_provider = \"pty-test\"",
        );
        std::fs::write(
            &config_path,
            format!(
                "{config}\n[model_providers.pty-test]\nname = \"PTY test provider\"\nbase_url = \"http://127.0.0.1:9/v1\"\n"
            ),
        )?;

        let socket = codex_app_server_client::app_server_control_socket_path(home.path())?;
        std::fs::create_dir_all(socket.parent().unwrap())?;
        let listener = std::os::unix::net::UnixListener::bind(socket.as_path())?;
        listener.set_nonblocking(true)?;
        let args = if scenario == "explicit" {
            vec!["-c", "features.api_key_model_discovery=false"]
        } else {
            vec!["-c", "features.api_key_model_discovery=true"]
        };
        let mut terminal = PtyCodex::start_cli(&cwd, home, &args)?;
        terminal.wait_for_startup()?;
        terminal.write_input(b"\x1b[200~/status\x1b[201~")?;
        terminal.wait_for_screen("/status")?;
        terminal.write_input(b"\r")?;
        terminal.wait_for_screen("Model:")?;
        ensure!(!terminal.screen_contains("unix://"));
        ensure!(
            listener
                .accept()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
            "an embedded launch attempted to discover the existing daemon"
        );
    }
    Ok(())
}
