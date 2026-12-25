#![cfg(test)]

use super::*;
use predicates::str::contains;

#[tokio::test]
async fn package_update_runs_outside_the_project_without_updating_a_daemon() -> anyhow::Result<()> {
    const CHILD: &str = "LEMEX_TEST_PACKAGE_UPDATE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return update_cli_and_daemon(
            UpdateAction::PnpmGlobalLatest,
            &CliConfigOverrides::default(),
        )
        .await;
    }
    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    codex_utils_cargo_bin::write_executable(
        &bin.path().join("pnpm"),
        "#!/bin/sh\npwd -P > \"$0.cwd\"\nprintf '%s\\n' \"$@\" > \"$0.args\"\n",
    )?;
    // A malformed daemon/config must not be read by an explicit npm package update.
    std::fs::write(project.path().join("config.toml"), "[invalid")?;
    let state = project.path().join("app-server-daemon");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join("settings.json"), "{invalid")?;
    let mut command = assert_cmd::Command::new(std::env::current_exe()?);
    command.args(["--exact", "daemon_update_tests::package_update_runs_outside_the_project_without_updating_a_daemon", "--nocapture"])
        .current_dir(project.path()).env_clear().env("LEMEX_HOME", project.path())
        .env("TMPDIR", project.path()).env("PATH", bin.path()).env(CHILD, "1");
    command
        .assert()
        .success()
        .stdout(contains("Update ran successfully"));
    let cwd = std::fs::read_to_string(bin.path().join("pnpm.cwd"))?;
    assert!(!std::path::Path::new(cwd.trim()).starts_with(project.path().canonicalize()?));
    let args = std::fs::read_to_string(bin.path().join("pnpm.args"))?;
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["add", "-g", "@lemmy00/lemex"]
    );
    assert!(!args.contains("@openai/codex"));
    Ok(())
}
