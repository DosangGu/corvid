//! Start and replace daemon processes independently of the presentation clients.

use std::path::{Path, PathBuf};

use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaemonStartupExited {
    pub exit_code: u32,
}

impl std::fmt::Display for DaemonStartupExited {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Corvid daemon exited during startup (exit code {}).",
            self.exit_code
        )
    }
}

impl std::error::Error for DaemonStartupExited {}

pub mod identity;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod upgrade;
#[cfg(windows)]
pub mod windows;

pub fn state_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    corvid_protocol::paths::state_directory(
        corvid_protocol::paths::StateRole::Daemon,
        override_path,
    )
}

async fn running_daemon_matches(runtime: &Path, previous_version: &str) -> bool {
    let endpoint = crate::ControlEndpoint::Local(runtime.to_path_buf());
    let Ok(link) = endpoint.interactive(Vec::new()).await else {
        return false;
    };
    link.session().daemon_version.as_deref() == Some(previous_version)
}

pub(super) async fn verify_managed_upgrade(
    runtime: &Path,
    state: &Path,
    own_version: &str,
    previous_version: &str,
) -> Result<()> {
    use corvid_protocol::ProtocolFault;

    let own = semver::Version::parse(own_version)?;
    let highest = corvid_update::daemon::highest_installed(state)?;
    if let Some((ref installed_version, _)) = highest {
        anyhow::ensure!(
            installed_version.cmp_precedence(&own).is_le(),
            ProtocolFault::new(
                "InstallationChanged",
                "the installed Corvid version changed; reconnect and retry",
            )
        );
    }

    let matches = if let Some((_, ref path)) = highest {
        verify_installed_version(path, previous_version)
            .await
            .is_ok()
            || running_daemon_matches(runtime, previous_version).await
    } else {
        running_daemon_matches(runtime, previous_version).await
    };

    anyhow::ensure!(
        matches,
        ProtocolFault::new(
            "InstallationChanged",
            "the installed Corvid version changed; reconnect and retry",
        )
    );
    Ok(())
}

async fn verify_installed_version(executable: &Path, previous_version: &str) -> Result<()> {
    use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};

    let mut command = async_process::Command::new(executable);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use async_process::windows::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let output = corvid_async::time::timeout(COMMAND_TIMEOUT, command.output()).await??;
    let response = std::str::from_utf8(&output.stdout)?.trim_end_matches(['\r', '\n']);
    let version = response
        .strip_prefix("corvid ")
        .or_else(|| response.strip_prefix("corvidd "));
    anyhow::ensure!(
        output.status.success() && version == Some(previous_version),
        ProtocolFault::new(
            "InstallationChanged",
            "the installed Corvid version changed; reconnect and retry"
        )
    );
    Ok(())
}
