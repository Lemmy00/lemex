#[cfg(any(not(debug_assertions), test))]
use codex_install_context::InstallContext;
#[cfg(any(not(debug_assertions), test))]
use codex_install_context::InstallMethod;
#[cfg(any(not(debug_assertions), test))]
use codex_install_context::StandalonePlatform;

/// Update action the CLI should perform after the TUI exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// Replace the local daemon after restoring the terminal.
    Daemon(DaemonUpdateSource),
    /// Update via `npm install -g @lemmy00/lemex@latest`.
    NpmGlobalLatest,
    /// Update via `bun install -g @lemmy00/lemex@latest`.
    BunGlobalLatest,
    /// Update via `vp install -g @lemmy00/lemex@latest`.
    VitePlusGlobalLatest,
    /// Update via `pnpm add -g @lemmy00/lemex@latest`.
    PnpmGlobalLatest,
    /// Update via `brew upgrade lemex`.
    BrewUpgrade,
    /// Update via `curl -fsSL https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.sh | LEMEX_NON_INTERACTIVE=1 sh`.
    StandaloneUnix,
    /// Update via `$env:LEMEX_NON_INTERACTIVE=1; irm https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.ps1 | iex`.
    StandaloneWindows,
}

impl UpdateAction {
    #[cfg(any(not(debug_assertions), test))]
    pub(crate) fn from_install_context(context: &InstallContext) -> Option<Self> {
        match &context.method {
            InstallMethod::Npm => Some(UpdateAction::NpmGlobalLatest),
            InstallMethod::Bun => Some(UpdateAction::BunGlobalLatest),
            InstallMethod::VitePlus => Some(UpdateAction::VitePlusGlobalLatest),
            InstallMethod::Pnpm => Some(UpdateAction::PnpmGlobalLatest),
            InstallMethod::Brew => Some(UpdateAction::BrewUpgrade),
            InstallMethod::Standalone { platform, .. } => Some(match platform {
                StandalonePlatform::Unix => UpdateAction::StandaloneUnix,
                StandalonePlatform::Windows => UpdateAction::StandaloneWindows,
            }),
            InstallMethod::Other => None,
        }
    }

    /// Returns the list of command-line arguments for invoking the update.
    pub fn command_args(self) -> (&'static str, &'static [&'static str]) {
        match self {
            UpdateAction::Daemon(source) => ("lemex", source.command_args()),
            UpdateAction::NpmGlobalLatest => ("npm", &["install", "-g", "@lemmy00/lemex"]),
            UpdateAction::BunGlobalLatest => ("bun", &["install", "-g", "@lemmy00/lemex"]),
            UpdateAction::VitePlusGlobalLatest => ("vp", &["install", "-g", "@lemmy00/lemex"]),
            UpdateAction::PnpmGlobalLatest => ("pnpm", &["add", "-g", "@lemmy00/lemex"]),
            UpdateAction::BrewUpgrade => ("brew", &["upgrade", "--cask", "lemex"]),
            UpdateAction::StandaloneUnix => (
                "sh",
                &[
                    "-c",
                    "curl -fsSL https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.sh | LEMEX_NON_INTERACTIVE=1 sh",
                ],
            ),
            UpdateAction::StandaloneWindows => (
                "powershell",
                &[
                    "-ExecutionPolicy",
                    "Bypass",
                    "-c",
                    "$env:LEMEX_NON_INTERACTIVE=1; irm https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.ps1 | iex",
                ],
            ),
        }
    }

    /// Returns string representation of the command-line arguments for invoking the update.
    pub fn command_str(self) -> String {
        let (command, args) = self.command_args();
        shlex::try_join(std::iter::once(command).chain(args.iter().copied()))
            .unwrap_or_else(|_| format!("{command} {}", args.join(" ")))
    }
}

#[cfg(not(debug_assertions))]
pub fn get_update_action() -> Option<UpdateAction> {
    UpdateAction::from_install_context(InstallContext::current())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;

    #[test]
    fn maps_install_context_to_update_action() {
        let native_release_dir =
            AbsolutePathBuf::from_absolute_path(std::env::temp_dir().join("native-release"))
                .expect("temp dir path should be absolute");

        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Other,
                package_layout: None,
                executable_stamp: None,
            }),
            None
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Npm,
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::NpmGlobalLatest)
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Bun,
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::BunGlobalLatest)
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Pnpm,
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::PnpmGlobalLatest)
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Brew,
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::BrewUpgrade)
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Standalone {
                    platform: StandalonePlatform::Unix,
                    release_dir: native_release_dir.clone(),
                    resources_dir: Some(native_release_dir.join("codex-resources")),
                },
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::StandaloneUnix)
        );
        assert_eq!(
            UpdateAction::from_install_context(&InstallContext {
                method: InstallMethod::Standalone {
                    platform: StandalonePlatform::Windows,
                    release_dir: native_release_dir.clone(),
                    resources_dir: Some(native_release_dir.join("codex-resources")),
                },
                package_layout: None,
                executable_stamp: None,
            }),
            Some(UpdateAction::StandaloneWindows)
        );
    }

    #[test]
    fn package_manager_updates_use_the_published_scoped_package() {
        for (action, program, verb) in [
            (UpdateAction::NpmGlobalLatest, "npm", "install"),
            (UpdateAction::BunGlobalLatest, "bun", "install"),
            (UpdateAction::VitePlusGlobalLatest, "vp", "install"),
            (UpdateAction::PnpmGlobalLatest, "pnpm", "add"),
        ] {
            assert_eq!(
                action.command_args(),
                (program, &[verb, "-g", "@lemmy00/lemex"][..])
            );
        }
    }

    #[test]
    fn standalone_update_commands_rerun_latest_installer() {
        assert_eq!(
            UpdateAction::StandaloneUnix.command_args(),
            (
                "sh",
                &[
                    "-c",
                    "curl -fsSL https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.sh | LEMEX_NON_INTERACTIVE=1 sh"
                ][..],
            )
        );
    }

    #[test]
    fn standalone_windows_update_command_reruns_latest_installer() {
        assert_eq!(
            UpdateAction::StandaloneWindows.command_args(),
            (
                "powershell",
                &[
                    "-ExecutionPolicy",
                    "Bypass",
                    "-c",
                    "$env:LEMEX_NON_INTERACTIVE=1; irm https://github.com/Lemmy00/lemex/raw/main/scripts/install/install.ps1 | iex"
                ][..],
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn standalone_unix_update_fails_when_installer_download_fails() {
        let (command, args) = UpdateAction::StandaloneUnix.command_args();
        let offline_command = args[1].replace("https://chatgpt.com", "file:///dev/null");
        assert_ne!(offline_command, args[1], "installer URL must be replaced");
        let output = std::process::Command::new(command)
            .args([args[0], &offline_command])
            .env_clear()
            .env("HOME", "/dev/null")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("run standalone Unix update command");

        assert!(!output.status.success(), "{output:?}");
    }
}

/// Package source explicitly selected by the user in the daemon menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonUpdateSource {
    ThisCli,
}

impl DaemonUpdateSource {
    pub fn command_args(self) -> &'static [&'static str] {
        match self {
            Self::ThisCli => &["app-server", "daemon", "update", "--from-cli", "--yes"],
        }
    }
}
