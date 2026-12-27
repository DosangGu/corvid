use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use super::{RemoteHost, relay_failure};

const MACOS_SCRIPT: &str = concat!(
    include_str!("bootstrap_macos.sh"),
    include_str!("bootstrap_common.sh")
);
const LINUX_SCRIPT: &str = concat!(
    include_str!("bootstrap_linux.sh"),
    include_str!("bootstrap_common.sh")
);
const WINDOWS_SCRIPT: &str = include_str!("bootstrap_windows.ps1");
const WINDOWS_INSTALL: &str = include_str!("install_windows.ps1");
const WINDOWS_PROBE: &str = r#"
if (PathDaemon) { [Console]::WriteLine('path') }
elseif (ManagedDaemon) { [Console]::WriteLine('managed') }
elseif (PathCli) { [Console]::WriteLine('path-cli') }
else { $null = RequireArchitecture; [Console]::WriteLine('missing') }
"#;
const WINDOWS_PLATFORM: &str = r#"
if ($env:OS -ne 'Windows_NT') { exit 70 }
[Console]::WriteLine('Windows')
"#;
const MAX_RESPONSE: usize = 64;
const MAX_PLUGIN_STDOUT: usize = 512 * 1024;
const MAX_PLUGIN_STDIN: usize = 64 * 1024 * 1024;
const PLUGIN_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BINARY: usize = 32 * 1024 * 1024;
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonInstallation {
    Path,
    Managed,
    PathCli,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    Linux,
    Macos,
    Windows,
}

impl RemoteHost {
    pub fn with_daemon(mut self, platform: HostPlatform, daemon: DaemonInstallation) -> Self {
        match &mut self {
            Self::Ssh(alias) => alias.desktop_daemon = Some((platform, daemon)),
            Self::Wsl(distribution) => distribution.daemon = Some(daemon),
        }
        self
    }

    pub async fn probe_platform(&self) -> Result<HostPlatform> {
        if matches!(self, Self::Wsl(_)) {
            let output = self.bootstrap("uname -s", None).await?;
            ensure!(
                response(&output) == b"Linux",
                "WSL distribution is not running Linux"
            );
            return Ok(HostPlatform::Linux);
        }
        // Start with a single shell-neutral read-only command. Never send the
        // POSIX bootstrap to a host that has not identified itself as Linux or Darwin.
        match self.bootstrap("uname -s", None).await {
            Ok(output) if response(&output) == b"Linux" => return Ok(HostPlatform::Linux),
            Ok(output) if response(&output) == b"Darwin" => return Ok(HostPlatform::Macos),
            Err(error) if !setup_unavailable(&error) => return Err(error),
            _ => {}
        }
        let command = windows_command(WINDOWS_PLATFORM);
        match self.bootstrap(&command, None).await {
            Ok(output) if response(&output) == b"Windows" => Ok(HostPlatform::Windows),
            Err(error) if !setup_unavailable(&error) => Err(error),
            _ => Err(unsupported_host().into()),
        }
    }

    pub async fn probe_daemon(&self, platform: HostPlatform) -> Result<Option<DaemonInstallation>> {
        let command = match platform {
            HostPlatform::Linux => linux_command("probe"),
            HostPlatform::Macos => macos_command("probe"),
            HostPlatform::Windows => windows_setup(WINDOWS_PROBE),
        };
        match response(&self.bootstrap(&command, None).await?) {
            b"path" => Ok(Some(DaemonInstallation::Path)),
            b"managed" => Ok(Some(DaemonInstallation::Managed)),
            b"path-cli" => Ok(Some(DaemonInstallation::PathCli)),
            b"missing" => Ok(None),
            _ => Err(
                ProtocolFault::new("BootstrapFailed", "unexpected daemon probe response").into(),
            ),
        }
    }

    pub async fn probe_daemon_target(&self, platform: HostPlatform) -> Result<&'static str> {
        let command = match platform {
            HostPlatform::Linux | HostPlatform::Macos => "uname -m".to_owned(),
            HostPlatform::Windows => windows_setup("[Console]::WriteLine((RequireArchitecture))"),
        };
        let output = self.bootstrap(&command, None).await?;
        daemon_target(platform, response(&output))
    }

    pub async fn install_daemon(
        &self,
        platform: HostPlatform,
        version: &str,
        binary: &[u8],
        sha256: &str,
    ) -> Result<()> {
        validate_semver(version)?;
        validate_payload(binary, sha256)?;
        match platform {
            HostPlatform::Linux | HostPlatform::Macos => {
                let header = format!("{} {sha256}\n", binary.len());
                self.bootstrap(
                    &unix_command(platform, &format!("install {version}")),
                    Some((header.as_bytes(), binary)),
                )
                .await?;
            }
            HostPlatform::Windows => {
                let archive = windows_archive(binary)?;
                let script = windows_install(version, binary.len(), sha256);
                self.bootstrap(&windows_setup(&script), Some((&[], &archive)))
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn daemon_version(
        &self,
        platform: HostPlatform,
        daemon: DaemonInstallation,
    ) -> Result<String> {
        let output = self
            .bootstrap(&daemon_command(platform, daemon, "--version"), None)
            .await?;
        let banner = std::str::from_utf8(response(&output))?;
        let version = banner
            .strip_prefix("corvid ")
            .or_else(|| banner.strip_prefix("corvidd "))
            .context("unexpected Corvid version response")?;
        Ok(version.to_owned())
    }

    pub async fn upgrade_managed_daemon(
        &self,
        platform: HostPlatform,
        target_version: &str,
        binary: &[u8],
        sha256: &str,
        previous_version: &str,
        expected_host: Option<Uuid>,
    ) -> Result<()> {
        validate_semver(target_version)?;
        validate_payload(binary, sha256)?;
        ensure!(
            !previous_version.is_empty()
                && previous_version
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-')),
            "invalid installed Corvid version"
        );
        let host = expected_host
            .map(|host| host.to_string())
            .unwrap_or_default();
        match platform {
            HostPlatform::Linux | HostPlatform::Macos => {
                let command = unix_command(
                    platform,
                    &format!("upgrade {target_version} {previous_version} {host}"),
                );
                let header = format!("{} {sha256}\n", binary.len());
                self.bootstrap(&command, Some((header.as_bytes(), binary)))
                    .await?;
            }
            HostPlatform::Windows => {
                let archive = windows_archive(binary)?;
                let script = windows_upgrade(
                    target_version,
                    binary.len(),
                    sha256,
                    previous_version,
                    &host,
                );
                self.bootstrap(&windows_setup(&script), Some((&[], &archive)))
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn ensure_daemon(
        &self,
        platform: HostPlatform,
        daemon: DaemonInstallation,
    ) -> Result<()> {
        let arguments = match platform {
            HostPlatform::Linux | HostPlatform::Macos => "ensure-daemon",
            HostPlatform::Windows => "ensure-daemon --ssh",
        };
        self.bootstrap(&daemon_command(platform, daemon, arguments), None)
            .await?;
        Ok(())
    }

    pub async fn probe_plugin_host(
        &self,
    ) -> Result<(HostPlatform, DaemonInstallation, &'static str)> {
        let platform = self.probe_platform().await?;
        let daemon = self
            .probe_daemon(platform)
            .await?
            .context("Corvid is not installed on this remote host")?;
        let target = self.probe_daemon_target(platform).await?;
        Ok((platform, daemon, target))
    }

    pub async fn run_plugin_command(
        &self,
        platform: HostPlatform,
        daemon: DaemonInstallation,
        args: &[&str],
        stdin_payload: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        validate_plugin_command_args(args)?;
        if let Some(bytes) = stdin_payload {
            ensure!(
                bytes.len() <= MAX_PLUGIN_STDIN,
                "plugin archive exceeds maximum transfer size"
            );
        }
        let arguments = format!("plugin {}", args.join(" "));
        let payload = stdin_payload.map(|bytes| (&[][..], bytes));
        let output = super::native::command_output(
            self.remote_command(&daemon_command(platform, daemon, &arguments))?,
            payload,
            MAX_PLUGIN_STDOUT + 1,
            PLUGIN_COMMAND_TIMEOUT,
            "remote plugin command timed out",
        )
        .await?;
        if !output.status.success() {
            if output.status.code() == Some(255) {
                return Err(relay_failure(&output.diagnostic).into());
            }
            let detail = String::from_utf8_lossy(&output.diagnostic);
            let message = detail.trim();
            if message.is_empty() {
                return Err(bootstrap_failure(output.status.code(), &output.diagnostic).into());
            }
            anyhow::bail!("{}", corvid_protocol::sanitize_fault_message(message));
        }
        ensure!(
            output.stdout.len() <= MAX_PLUGIN_STDOUT,
            "remote plugin response is too large"
        );
        Ok(output.stdout)
    }

    pub async fn run_mcp_command(
        &self,
        platform: HostPlatform,
        daemon: DaemonInstallation,
        args: &[&str],
    ) -> Result<Vec<u8>> {
        validate_mcp_command_args(args)?;
        let arguments = format!("mcp {}", args.join(" "));
        let output = super::native::command_output(
            self.remote_command(&daemon_command(platform, daemon, &arguments))?,
            None,
            MAX_PLUGIN_STDOUT + 1,
            PLUGIN_COMMAND_TIMEOUT,
            "remote mcp command timed out",
        )
        .await?;
        if !output.status.success() {
            if output.status.code() == Some(255) {
                return Err(relay_failure(&output.diagnostic).into());
            }
            let detail = String::from_utf8_lossy(&output.diagnostic);
            let message = detail.trim();
            if message.is_empty() {
                return Err(bootstrap_failure(output.status.code(), &output.diagnostic).into());
            }
            anyhow::bail!("{}", corvid_protocol::sanitize_fault_message(message));
        }
        ensure!(
            output.stdout.len() <= MAX_PLUGIN_STDOUT,
            "remote mcp response is too large"
        );
        Ok(output.stdout)
    }

    async fn bootstrap(&self, command: &str, payload: Option<(&[u8], &[u8])>) -> Result<Vec<u8>> {
        let output = super::native::command_output(
            self.remote_command(command)?,
            payload,
            MAX_RESPONSE + 1,
            BOOTSTRAP_TIMEOUT,
            "daemon setup timed out",
        )
        .await?;
        if !output.status.success() {
            return Err(bootstrap_failure(output.status.code(), &output.diagnostic).into());
        }
        ensure!(
            output.stdout.len() <= MAX_RESPONSE,
            "daemon setup response is too large"
        );
        Ok(output.stdout)
    }
}

fn validate_plugin_command_args(args: &[&str]) -> Result<()> {
    ensure!(
        !args.is_empty() && args.len() <= 12,
        "invalid plugin command args"
    );
    for arg in args {
        ensure!(
            !arg.is_empty()
                && arg.len() <= 128
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            "unsafe remote plugin argument '{arg}'"
        );
    }
    Ok(())
}

fn validate_mcp_command_args(args: &[&str]) -> Result<()> {
    match args {
        ["status"] => Ok(()),
        ["install" | "uninstall", agent] if matches!(*agent, "claude" | "codex" | "agy") => Ok(()),
        ["install" | "uninstall", agent, "--no-skill"]
            if matches!(*agent, "claude" | "codex" | "agy") =>
        {
            Ok(())
        }
        _ => anyhow::bail!("unsupported remote mcp command arguments"),
    }
}

fn validate_semver(version: &str) -> Result<()> {
    ensure!(
        !version.is_empty()
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-')),
        "invalid Corvid version"
    );
    semver::Version::parse(version).context("invalid Corvid version")?;
    Ok(())
}

fn validate_payload(binary: &[u8], sha256: &str) -> Result<()> {
    ensure!(
        !binary.is_empty() && binary.len() <= MAX_BINARY,
        "daemon binary exceeds the transfer limit or is empty"
    );
    ensure!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid daemon SHA-256"
    );
    Ok(())
}

pub(super) fn daemon_command(
    platform: HostPlatform,
    daemon: DaemonInstallation,
    arguments: &str,
) -> String {
    match platform {
        HostPlatform::Linux | HostPlatform::Macos => {
            let mode = match daemon {
                DaemonInstallation::Path => "path",
                DaemonInstallation::Managed => "managed",
                DaemonInstallation::PathCli => "path-cli",
            };
            unix_command(platform, &format!("{mode} {arguments}"))
        }
        HostPlatform::Windows => {
            let resolve = match daemon {
                DaemonInstallation::Path => "PathDaemon",
                DaemonInstallation::Managed => "ManagedDaemon",
                DaemonInstallation::PathCli => "PathCli",
            };
            windows_setup(&format!("RunDaemon ({resolve}) '{arguments}'"))
        }
    }
}

pub(super) fn linux_command(arguments: &str) -> String {
    // The command and arguments are fixed. The artifact header and bytes travel over stdin.
    let script = LINUX_SCRIPT.replace('\'', "'\\''");
    format!("sh -c '{script}' corvid-ssh {arguments}")
}

fn unix_command(platform: HostPlatform, arguments: &str) -> String {
    match platform {
        HostPlatform::Macos => macos_command(arguments),
        HostPlatform::Linux => linux_command(arguments),
        HostPlatform::Windows => unreachable!("Windows uses PowerShell"),
    }
}

fn macos_command(arguments: &str) -> String {
    let script = MACOS_SCRIPT.replace('\'', "'\\''");
    format!("sh -c '{script}' corvid-ssh {arguments}")
}

fn windows_setup(action: &str) -> String {
    windows_command(&format!("{WINDOWS_SCRIPT}\n{action}"))
}

fn windows_install(version: &str, size: usize, sha256: &str) -> String {
    format!("$targetVer = '{version}'\n$size = {size}\n$sha = '{sha256}'\n{WINDOWS_INSTALL}")
}

fn windows_upgrade(
    target_version: &str,
    size: usize,
    sha256: &str,
    previous_version: &str,
    host: &str,
) -> String {
    let install = windows_install(target_version, size, sha256);
    format!("$version = '{previous_version}'\n$hostId = '{host}'\n{install}")
}

fn windows_archive(binary: &[u8]) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::with_capacity(binary.len() + 2048));
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(binary.len() as u64);
    header.set_mode(0o600);
    archive.append_data(&mut header, "corvid.exe", binary)?;
    Ok(archive.into_inner()?)
}

fn windows_command(script: &str) -> String {
    // A fixed expression with an ASCII payload works through cmd.exe and
    // PowerShell. UTF-16LE -EncodedCommand would exceed cmd.exe's length limit.
    let encoded = STANDARD.encode(script);
    format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -Command \"iex([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))\""
    )
}

fn response(output: &[u8]) -> &[u8] {
    output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(output)
}

fn setup_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ProtocolFault>()
        .is_some_and(|fault| matches!(fault.code.as_str(), "BootstrapFailed" | "UnsupportedHost"))
}

fn unsupported_host() -> ProtocolFault {
    ProtocolFault::new(
        "UnsupportedHost",
        "automatic installation requires Linux or Windows on x64/ARM64, or macOS Apple Silicon",
    )
}

fn daemon_target(platform: HostPlatform, architecture: &[u8]) -> Result<&'static str> {
    match (platform, architecture) {
        (HostPlatform::Linux, b"x86_64") => Ok("x86_64-unknown-linux-musl"),
        (HostPlatform::Linux, b"aarch64" | b"arm64") => Ok("aarch64-unknown-linux-musl"),
        (HostPlatform::Windows, b"AMD64") => Ok("x86_64-pc-windows-msvc"),
        (HostPlatform::Windows, b"ARM64") => Ok("aarch64-pc-windows-msvc"),
        (HostPlatform::Macos, b"arm64") => Ok("aarch64-apple-darwin"),
        _ => Err(unsupported_host().into()),
    }
}

fn bootstrap_failure(code: Option<i32>, diagnostic: &[u8]) -> ProtocolFault {
    let (code, message) = match code {
        Some(255) => return relay_failure(diagnostic),
        Some(70) => return unsupported_host(),
        Some(71) => (
            "UnsafeInstallPath",
            "the remote Corvid home or runtime path is unsafe",
        ),
        Some(72) => (
            "InvalidDaemonBundle",
            "the remote daemon size or SHA-256 did not match",
        ),
        Some(74) => (
            "InstallationChanged",
            "a Corvid installation already exists. Connect again to use it",
        ),
        Some(75) => (
            "WindowsTarUnavailable",
            "Windows SSH installation requires the system tar.exe",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("DaemonBusy:") => (
            "DaemonBusy",
            "this daemon cannot hand off a live terminal. Close unsupported terminals or restart it once with the updated build",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("InputBusy:") => (
            "InputBusy",
            "finish the active paste or view operation and retry the upgrade",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("HostMismatch:") => (
            "HostMismatch",
            "connection points to a different Corvid host",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("InstallationChanged:") => (
            "InstallationChanged",
            "the installed Corvid version changed; reconnect and retry",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("UnsupportedCapability:")
            || String::from_utf8_lossy(diagnostic).contains("ProtocolMismatch:") =>
        {
            (
                "ManualUpgradeRequired",
                "close live terminals and restart Corvid with the updated binary on the execution host",
            )
        }
        _ if String::from_utf8_lossy(diagnostic).contains("The Corvid daemon is missing.") => (
            "DaemonMissing",
            "the Corvid daemon is not installed on the execution host",
        ),
        _ if String::from_utf8_lossy(diagnostic).contains("path must be shorter than SUN_LEN") => (
            "RuntimePathTooLong",
            "the remote runtime path is too long. Set a shorter private CORVID_RUNTIME_DIR",
        ),
        _ if String::from_utf8_lossy(diagnostic)
            .contains("unrecognized subcommand 'ensure-daemon'")
            || String::from_utf8_lossy(diagnostic).contains("unexpected argument '--ssh'") =>
        {
            (
                "UpgradeRequired",
                "the installed Corvid cannot start through the relay. Update it or start it on the remote host",
            )
        }
        _ => (
            "BootstrapFailed",
            "unable to install or start the remote Corvid daemon",
        ),
    };
    ProtocolFault::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_daemon_for_the_remote_architecture() {
        for (platform, architecture, expected) in [
            (HostPlatform::Linux, "x86_64", "x86_64-unknown-linux-musl"),
            (HostPlatform::Linux, "aarch64", "aarch64-unknown-linux-musl"),
            (HostPlatform::Linux, "arm64", "aarch64-unknown-linux-musl"),
            (HostPlatform::Windows, "AMD64", "x86_64-pc-windows-msvc"),
            (HostPlatform::Windows, "ARM64", "aarch64-pc-windows-msvc"),
            (HostPlatform::Macos, "arm64", "aarch64-apple-darwin"),
        ] {
            assert_eq!(
                daemon_target(platform, architecture.as_bytes()).unwrap(),
                expected
            );
        }
        for platform in [
            HostPlatform::Linux,
            HostPlatform::Windows,
            HostPlatform::Macos,
        ] {
            for architecture in [b"i686".as_slice(), b"armv7l", b"", b"aarch64\nextra"] {
                assert!(daemon_target(platform, architecture).is_err());
            }
        }
        assert!(daemon_target(HostPlatform::Macos, b"x86_64").is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_install_verifies_payload_before_atomic_publication() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        let payload = b"#!/bin/sh\nprintf 'corvid fixture\\n'\n";
        let source = directory.path().join("payload");
        std::fs::write(&source, payload).unwrap();
        let checksum = Command::new("shasum")
            .args(["-a", "256"])
            .arg(source)
            .output()
            .unwrap();
        assert!(checksum.status.success());
        let checksum = String::from_utf8(checksum.stdout).unwrap();
        let checksum = checksum.split_whitespace().next().unwrap();
        let installed = directory
            .path()
            .join("Library/Application Support/Corvid/daemon/daemon-bin")
            .join(env!("CARGO_PKG_VERSION"))
            .join("aarch64-apple-darwin/corvidd");
        for valid in [false, true, true] {
            let mut child = Command::new("sh")
                .args([
                    "-c",
                    &macos_command(&format!("install {}", env!("CARGO_PKG_VERSION"))),
                ])
                .env("HOME", directory.path())
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            writeln!(
                input,
                "{} {}",
                payload.len(),
                if valid {
                    checksum.to_owned()
                } else {
                    "0".repeat(64)
                }
            )
            .unwrap();
            input.write_all(payload).unwrap();
            drop(input);
            assert_eq!(child.wait().unwrap().success(), valid);
            assert_eq!(installed.exists(), valid);
            if valid {
                assert_eq!(std::fs::read(&installed).unwrap(), payload);
                assert_eq!(
                    installed.metadata().unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unix_bootstrap_preserves_runtime_locale() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        // Managed installations reject world-writable ancestors such as /tmp.
        let directory = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        let home = directory.path();
        let xdg_state = home.join("state");
        let target = if cfg!(target_os = "macos") {
            "aarch64-apple-darwin"
        } else if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let state_root = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Corvid/daemon")
        } else {
            xdg_state.join("corvid")
        };
        let store = state_root.join("daemon-bin");
        let ver_dir = store.join(env!("CARGO_PKG_VERSION"));
        let target_dir = ver_dir.join(target);
        std::fs::create_dir_all(&target_dir).unwrap();
        for dir in [&store, &ver_dir, &target_dir] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let binary = b"#!/bin/sh\nprintf '%s\\n' \"${LC_ALL+set}\" \"${LC_ALL-unset}\" \"${LANG-unset}\" \"${LC_CTYPE-unset}\"\n";
        for path in [
            home.join("corvidd"),
            home.join("corvid"),
            target_dir.join("corvidd"),
        ] {
            std::fs::write(&path, binary).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = format!("{}:/usr/bin:/bin", home.display());
        let mut checksum = Command::new(if cfg!(target_os = "macos") {
            "shasum"
        } else {
            "sha256sum"
        });
        if cfg!(target_os = "macos") {
            checksum.args(["-a", "256"]);
        }
        let checksum = checksum.arg(home.join("corvidd")).output().unwrap();
        assert!(checksum.status.success());
        let checksum = String::from_utf8(checksum.stdout).unwrap();
        let checksum = checksum.split_whitespace().next().unwrap();
        let header = format!("{} {checksum}\n", binary.len());
        let upgrade_args = format!("upgrade {} 0.1.0", env!("CARGO_PKG_VERSION"));

        for mode in [
            "path",
            "path-cli",
            "managed",
            "auto-path",
            "auto-managed",
            "upgrade",
        ] {
            let arguments = match mode {
                "auto-path" | "auto-managed" => "auto",
                "upgrade" => upgrade_args.as_str(),
                _ => mode,
            };
            let path = if matches!(mode, "auto-managed" | "upgrade") {
                "/usr/bin:/bin"
            } else {
                &path
            };
            for locale in [None, Some(""), Some("C"), Some("C.UTF-8")] {
                let mut command = Command::new("sh");
                command
                    .args([
                        "-c",
                        &unix_command(
                            if cfg!(target_os = "macos") {
                                HostPlatform::Macos
                            } else {
                                HostPlatform::Linux
                            },
                            arguments,
                        ),
                    ])
                    .env("HOME", home)
                    .env("XDG_STATE_HOME", &xdg_state)
                    .env("PATH", path)
                    .env("CORVID_RUNTIME_DIR", home.join("runtime"))
                    .env("LANG", "C.UTF-8")
                    .env("LC_CTYPE", "C.UTF-8")
                    .env_remove("LC_ALL")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(locale) = locale {
                    command.env("LC_ALL", locale);
                }
                let mut child = command.spawn().unwrap();
                let mut input = child.stdin.take().unwrap();
                if mode == "upgrade" {
                    input.write_all(header.as_bytes()).unwrap();
                    input.write_all(binary).unwrap();
                }
                drop(input);
                let output = child.wait_with_output().unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let expected = format!(
                    "{}\n{}\nC.UTF-8\nC.UTF-8\n",
                    if locale.is_some() { "set" } else { "" },
                    locale.unwrap_or("unset")
                );
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    expected,
                    "{mode}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_bootstrap_uses_a_private_runtime_when_xdg_is_unsafe() {
        use std::fs;
        use std::io::Write;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::path::Path;
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let home = directory.path();
        let managed = home.join(".corvid");
        fs::create_dir(&managed).unwrap();
        fs::set_permissions(&managed, fs::Permissions::from_mode(0o700)).unwrap();
        let xdg_state = home.join("state");
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let store = xdg_state.join("corvid/daemon-bin");
        let ver_dir = store.join(env!("CARGO_PKG_VERSION"));
        let target_dir = ver_dir.join(target);
        fs::create_dir_all(&target_dir).unwrap();
        for dir in [&store, &ver_dir, &target_dir] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let daemon = target_dir.join("corvidd");
        let binary = b"#!/bin/sh\ntest -z \"${CORVID_WSL_BOOTSTRAP+x}\" || exit 1\nprintf '%s\\n' \"${CORVID_RUNTIME_DIR:-$XDG_RUNTIME_DIR/corvid}\" \"$XDG_RUNTIME_DIR\"\n";
        fs::write(&daemon, binary).unwrap();
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700)).unwrap();

        let writable = home.join("wslg");
        let unsafe_xdg = writable.join("runtime-dir");
        fs::create_dir_all(&unsafe_xdg).unwrap();
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o1777)).unwrap();
        let safe_xdg = home.join("user runtime");
        fs::create_dir(&safe_xdg).unwrap();
        let symlink_xdg = home.join("linked runtime");
        symlink(&safe_xdg, &symlink_xdg).unwrap();
        let public_xdg = home.join("public socket directory");
        fs::create_dir_all(public_xdg.join("corvid")).unwrap();
        fs::set_permissions(public_xdg.join("corvid"), fs::Permissions::from_mode(0o755)).unwrap();

        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let fallback = managed.join(format!("r-{}", &boot_id[..23]));
        let xdg_runtime = safe_xdg.join("corvid");
        let explicit = home.join("explicit");
        let digest = Command::new("sha256sum").arg(&daemon).output().unwrap();
        assert!(digest.status.success());
        let digest = std::str::from_utf8(&digest.stdout).unwrap();
        let header = format!(
            "{} {}\n",
            binary.len(),
            digest.split_whitespace().next().unwrap()
        );
        let upgrade_cmd = format!("upgrade {} 0.2.5", env!("CARGO_PKG_VERSION"));

        for (xdg, override_path, expected) in [
            (unsafe_xdg.as_path(), None, &fallback),
            (&symlink_xdg, None, &fallback),
            (&public_xdg, None, &fallback),
            (&safe_xdg, None, &xdg_runtime),
            (Path::new(""), None, &fallback),
            (&unsafe_xdg, Some(&explicit), &explicit),
        ] {
            for arguments in [
                "auto control --stdio",
                "managed terminal-relay",
                "managed ensure-daemon",
                upgrade_cmd.as_str(),
            ] {
                let remote = super::super::wsl::shell_command(&linux_command(arguments));
                let mut command = Command::new("sh");
                command
                    .args(["-c", &remote])
                    .env("HOME", home)
                    .env("XDG_STATE_HOME", &xdg_state)
                    .env("PATH", "/usr/bin:/bin")
                    .env("XDG_RUNTIME_DIR", xdg)
                    .env_remove("CORVID_RUNTIME_DIR")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(path) = override_path {
                    command.env("CORVID_RUNTIME_DIR", path);
                }
                let mut child = command.spawn().unwrap();
                let mut input = child.stdin.take().unwrap();
                if arguments.starts_with("upgrade ") {
                    input.write_all(header.as_bytes()).unwrap();
                    input.write_all(binary).unwrap();
                }
                drop(input);
                let output = child.wait_with_output().unwrap();
                assert!(
                    output.status.success(),
                    "{arguments} with {}: {}",
                    xdg.display(),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    format!("{}\n{}\n", expected.display(), xdg.display()),
                    "{arguments}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_bootstrap_prefers_daemon_bin_semver_and_allows_path_cli_upgrades() {
        use std::io::Write;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let home = directory.path();
        let xdg_state = home.join("state");
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let run = |args: &str, path: &str, stdin_bytes: Option<&[u8]>| {
            let mut command = Command::new("sh");
            command
                .args(["-c", &linux_command(args)])
                .env("HOME", home)
                .env("XDG_STATE_HOME", &xdg_state)
                .env("PATH", path)
                .env("CORVID_RUNTIME_DIR", home.join("rt"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command.spawn().unwrap();
            if let Some(bytes) = stdin_bytes {
                child.stdin.take().unwrap().write_all(bytes).unwrap();
            } else {
                drop(child.stdin.take());
            }
            child.wait_with_output().unwrap()
        };

        // Empty host -> missing.
        let out = run("probe", "/usr/bin:/bin", None);
        assert!(out.status.success());
        assert_eq!(response(&out.stdout), b"missing");

        // CLI-only corvid on PATH -> path-cli, and install into daemon-bin succeeds.
        let cli_bin = home.join("cli-bin");
        std::fs::create_dir(&cli_bin).unwrap();
        let cli = cli_bin.join("corvid");
        std::fs::write(&cli, b"#!/bin/sh\necho cli\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cli_path = format!("{}:/usr/bin:/bin", cli_bin.display());
        let out = run("probe", &cli_path, None);
        assert!(out.status.success());
        assert_eq!(response(&out.stdout), b"path-cli");

        let payload = b"#!/bin/sh\necho daemon-new\n";
        let payload_file = home.join("payload");
        std::fs::write(&payload_file, payload).unwrap();
        let digest = Command::new("sha256sum")
            .arg(&payload_file)
            .output()
            .unwrap();
        let digest = String::from_utf8(digest.stdout).unwrap();
        let sha = digest.split_whitespace().next().unwrap();
        let mut stdin_data = format!("{} {sha}\n", payload.len()).into_bytes();
        stdin_data.extend_from_slice(payload);

        let out = run("install 0.13.1", &cli_path, Some(&stdin_data));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let installed_0131 = xdg_state
            .join("corvid/daemon-bin/0.13.1")
            .join(target)
            .join("corvidd");
        assert_eq!(std::fs::read(&installed_0131).unwrap(), payload);
        let current_link = xdg_state.join("corvid/daemon-bin/current");
        assert_eq!(
            std::fs::read_link(&current_link).unwrap(),
            std::path::PathBuf::from("0.13.1")
                .join(target)
                .join("corvidd")
        );

        // Add multiple SemVer versions; 0.13.2 must win over 0.13.1, 0.13.1-rc.1, and 0.9.0.
        for (ver, tag) in [
            ("0.9.0", "v090"),
            ("0.13.1-rc.1", "v0131rc1"),
            ("0.13.2", "v0132"),
        ] {
            let dir = xdg_state.join("corvid/daemon-bin").join(ver).join(target);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(
                xdg_state.join("corvid/daemon-bin").join(ver),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let bin = dir.join("corvidd");
            std::fs::write(&bin, format!("#!/bin/sh\necho {tag}\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::create_dir_all(xdg_state.join("corvid/daemon-bin/not-a-semver")).unwrap();

        let out = run("probe", &cli_path, None);
        assert!(out.status.success());
        assert_eq!(response(&out.stdout), b"managed");

        let out = run("managed", &cli_path, None);
        assert!(out.status.success());
        assert_eq!(response(&out.stdout), b"v0132");

        // Standalone corvidd on PATH takes precedence and blocks install (exit 74).
        let daemon_bin = home.join("daemon-path");
        std::fs::create_dir(&daemon_bin).unwrap();
        std::fs::write(daemon_bin.join("corvidd"), b"#!/bin/sh\necho pathd\n").unwrap();
        std::fs::set_permissions(
            daemon_bin.join("corvidd"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let daemon_path = format!("{}:{}", daemon_bin.display(), cli_path);
        let out = run("probe", &daemon_path, None);
        assert!(out.status.success());
        assert_eq!(response(&out.stdout), b"path");
        let out = run("install 0.13.3", &daemon_path, Some(&stdin_data));
        assert_eq!(out.status.code(), Some(74));

        // Symlinked daemon-bin is rejected with exit 71.
        let store = xdg_state.join("corvid/daemon-bin");
        let backup_store = home.join("store-bak");
        std::fs::rename(&store, &backup_store).unwrap();
        symlink(&backup_store, &store).unwrap();
        let out = run("probe", "/usr/bin:/bin", None);
        assert_eq!(out.status.code(), Some(71));
    }

    #[test]
    fn windows_commands_fit_the_default_ssh_shell_limit() {
        assert!(
            windows_setup(&windows_install(
                env!("CARGO_PKG_VERSION"),
                MAX_BINARY,
                &"0".repeat(64)
            ))
            .len()
                < 8000
        );
        assert!(
            windows_setup(&windows_upgrade(
                env!("CARGO_PKG_VERSION"),
                MAX_BINARY,
                &"0".repeat(64),
                &"0".repeat(MAX_RESPONSE),
                &Uuid::nil().to_string(),
            ))
            .len()
                < 8000
        );
        for daemon in [
            DaemonInstallation::Managed,
            DaemonInstallation::Path,
            DaemonInstallation::PathCli,
        ] {
            assert!(daemon_command(HostPlatform::Windows, daemon, "control --stdio").len() < 8000);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_install_verifies_before_publishing_and_preserves_existing_files() {
        use std::io::Write;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir().unwrap();
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-msvc"
        };
        let managed = directory
            .path()
            .join("Corvid/daemon/daemon-bin")
            .join(env!("CARGO_PKG_VERSION"))
            .join(target)
            .join("corvidd.exe");
        let invoke = |action: &str, input: &[u8]| {
            // Exercise cmd.exe quoting without using the user's install directory.
            let action = format!(
                "$base = $env:CORVID_TEST_INSTALL_ROOT\nfunction PathDaemon {{}}\nfunction PathCli {{}}\n{action}"
            );
            let command = windows_setup(&action);
            let mut child = Command::new("cmd.exe")
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{command}\""))
                .env("CORVID_TEST_INSTALL_ROOT", directory.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            child.wait_with_output().unwrap()
        };
        let assert_status = |output: &std::process::Output, code| {
            assert_eq!(
                output.status.code(),
                Some(code),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let probe = invoke(WINDOWS_PROBE, b"");
        assert_status(&probe, 0);
        assert_eq!(response(&probe.stdout), b"missing");
        for (input, sha) in [(&b"ab"[..], digest), (&b"abc"[..], &"0".repeat(64))] {
            let script = windows_install(env!("CARGO_PKG_VERSION"), 3, sha);
            assert_status(&invoke(&script, &windows_archive(input).unwrap()), 72);
            assert!(!managed.exists());
        }
        let script = windows_install(env!("CARGO_PKG_VERSION"), 3, digest);
        let archive = windows_archive(b"abc").unwrap();
        assert_status(&invoke(&script, &archive), 0);
        assert_status(&invoke(&script, &archive), 0);
        assert_eq!(std::fs::read(&managed).unwrap(), b"abc");
        let probe = invoke(WINDOWS_PROBE, b"");
        assert_status(&probe, 0);
        assert_eq!(response(&probe.stdout), b"managed");

        std::fs::write(&managed, b"existing").unwrap();
        assert_status(&invoke(&script, &archive), 74);
        assert_eq!(std::fs::read(&managed).unwrap(), b"existing");
    }

    #[test]
    fn validates_remote_plugin_command_arguments() {
        assert!(validate_plugin_command_args(&["list", "--json"]).is_ok());
        assert!(
            validate_plugin_command_args(&[
                "install-stdin",
                "--sha256",
                &"a".repeat(64),
                "--id",
                "community.sample",
                "--json"
            ])
            .is_ok()
        );
        assert!(validate_plugin_command_args(&[]).is_err());
        assert!(validate_plugin_command_args(&["list", "; rm -rf /"]).is_err());
        assert!(validate_plugin_command_args(&["list", "$(whoami)"]).is_err());
        assert!(validate_plugin_command_args(&["list", "bad\narg"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_bootstrap_scripts_pass_sh_syntax_check() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        for (name, script) in [("linux", LINUX_SCRIPT), ("macos", MACOS_SCRIPT)] {
            let mut child = Command::new("sh")
                .arg("-n")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{name} bootstrap script failed sh -n: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_bootstrap_scripts_pass_powershell_ast_syntax_check() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let ast_checker = r#"
$src = [Console]::In.ReadToEnd()
$tokens = $null
$errors = $null
$null = [System.Management.Automation.Language.Parser]::ParseInput($src, [ref]$tokens, [ref]$errors)
if ($errors -and $errors.Count -gt 0) {
    foreach ($e in $errors) { [Console]::Error.WriteLine($e.ToString()) }
    exit 1
}
"#;
        for (name, script) in [
            ("WINDOWS_SCRIPT", WINDOWS_SCRIPT),
            ("WINDOWS_INSTALL", WINDOWS_INSTALL),
            ("WINDOWS_PROBE", WINDOWS_PROBE),
        ] {
            let mut child = Command::new("powershell.exe")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    ast_checker,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{name} failed PowerShell AST syntax check: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_bootstrap_semver_selection_path_cli_and_security_rejections() {
        use std::io::Write;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-msvc"
        };
        let cli_dir = root.join("cli-bin");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::write(cli_dir.join("corvid.exe"), []).unwrap();
        let sys_root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let system32 = sys_root.join("System32");
        let ps_dir = system32.join("WindowsPowerShell/v1.0");
        let cli_path = std::env::join_paths([&cli_dir, &system32, &ps_dir]).unwrap();

        let invoke = |action: &str, input: &[u8], path_override: Option<&std::ffi::OsStr>| {
            let action = format!("$base = $env:CORVID_TEST_INSTALL_ROOT\n{action}");
            let command = windows_setup(&action);
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{command}\""))
                .env("CORVID_TEST_INSTALL_ROOT", root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(p) = path_override {
                cmd.env("PATH", p);
            }
            let mut child = cmd.spawn().unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            child.wait_with_output().unwrap()
        };

        // 1. path-cli detection when only corvid.exe is on PATH.
        let out = invoke(WINDOWS_PROBE, b"", Some(&cli_path));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(response(&out.stdout), b"path-cli");

        // 2. Multi-version SemVerGt selection: 0.13.2 beats 0.13.1-rc.1 and 0.9.0; non-SemVer ignored.
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let archive = windows_archive(b"abc").unwrap();
        for ver in ["0.9.0", "0.13.1-rc.1", "0.13.2"] {
            let script = windows_install(ver, 3, digest);
            let res = invoke(&script, &archive, Some(&cli_path));
            assert!(
                res.status.success(),
                "install {ver} failed: {}",
                String::from_utf8_lossy(&res.stderr)
            );
        }
        let store = root.join("Corvid").join("daemon").join("daemon-bin");
        std::fs::create_dir_all(store.join("not-a-semver")).unwrap();
        let out = invoke(
            "[Console]::WriteLine((ManagedDaemon))",
            b"",
            Some(&cli_path),
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected_0132 = store.join("0.13.2").join(target).join("corvidd.exe");
        assert_eq!(
            String::from_utf8_lossy(response(&out.stdout)),
            expected_0132.to_string_lossy()
        );

        // 3. PathDaemon on PATH blocks install with exit 74.
        let daemon_dir = root.join("daemon-bin-path");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        std::fs::write(daemon_dir.join("corvidd.exe"), []).unwrap();
        let daemon_path = std::env::join_paths([&daemon_dir, &system32, &ps_dir]).unwrap();
        let out = invoke(
            &windows_install("0.14.0", 3, digest),
            &archive,
            Some(&daemon_path),
        );
        assert_eq!(out.status.code(), Some(74));

        // 4. Unprotected ACL on daemon-bin is rejected with exit 71.
        let icacls = Command::new("icacls")
            .arg(&store)
            .arg("/inheritance:e")
            .output()
            .unwrap();
        assert!(icacls.status.success());
        let out = invoke(WINDOWS_PROBE, b"", Some(&cli_path));
        assert_eq!(out.status.code(), Some(71));

        // 5. Directory junction at daemon-bin is rejected with exit 71.
        let backup = root.join("store-bak");
        std::fs::rename(&store, &backup).unwrap();
        let mklink = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&store)
            .arg(&backup)
            .output()
            .unwrap();
        assert!(mklink.status.success());
        let out = invoke(WINDOWS_PROBE, b"", Some(&cli_path));
        assert_eq!(out.status.code(), Some(71));
    }

    #[test]
    fn validates_mcp_command_allowlist() {
        assert!(validate_mcp_command_args(&["status"]).is_ok());
        assert!(validate_mcp_command_args(&["install", "agy"]).is_ok());
        assert!(validate_mcp_command_args(&["uninstall", "claude", "--no-skill"]).is_ok());
        assert!(validate_mcp_command_args(&["install", "evil"]).is_err());
        assert!(validate_mcp_command_args(&["serve"]).is_err());
        assert!(validate_mcp_command_args(&[]).is_err());
    }
}
