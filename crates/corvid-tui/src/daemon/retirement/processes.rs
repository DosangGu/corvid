#[cfg(windows)]
use async_process::windows::CommandExt;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

pub(crate) struct Running {
    #[cfg(windows)]
    pub pid: u32,
    pub image: PathBuf,
    pub args: Vec<OsString>,
}

impl Running {
    pub fn option(&self, name: &str) -> Option<&OsStr> {
        let mut idx = 0;
        while let Some(arg) = self.args.get(idx) {
            if arg == name {
                return self.args.get(idx + 1).map(OsString::as_os_str);
            }
            if let Some(text) = arg.to_str()
                && let Some(rest) = text.strip_prefix(name)
                && let Some(val) = rest.strip_prefix('=')
            {
                return Some(OsStr::new(val));
            }
            idx += 1;
        }
        None
    }

    pub fn subcommand_index(&self) -> Option<usize> {
        let mut idx = 0;
        while let Some(arg) = self.args.get(idx) {
            let text = arg.to_str()?;
            if text == "--" {
                return self.args.get(idx + 1).map(|_| idx + 1);
            }
            if text == "--runtime-dir" {
                idx += 2;
                continue;
            }
            if text.starts_with("--runtime-dir=") {
                idx += 1;
                continue;
            }
            if text.starts_with('-') {
                return None;
            }
            return Some(idx);
        }
        None
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn subcommand(&self) -> Option<&OsStr> {
        self.subcommand_index()
            .and_then(|idx| self.args.get(idx).map(OsString::as_os_str))
    }

    pub fn daemon(&self) -> bool {
        let Some(idx) = self.subcommand_index() else {
            return false;
        };
        self.args.get(idx).is_some_and(|a| a == "daemon")
            && self.args[idx + 1..].iter().any(|a| a == "--autostarted")
    }

    pub fn monitor(&self) -> bool {
        let Some(idx) = self.subcommand_index() else {
            return false;
        };
        self.args.get(idx).is_some_and(|a| a == "companion")
            && self.args[idx + 1..].iter().any(|a| a == "run")
    }
}

pub(crate) fn snapshot(packages: &[PathBuf], runtime: &Path) -> Result<Vec<Running>> {
    let mut system = System::new().context("could not initialize local process enumeration")?;
    let images = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, images);
    ensure!(
        system
            .process(sysinfo::Pid::from_u32(std::process::id()))
            .and_then(|p| p.exe())
            .is_some(),
        "could not enumerate local executable images"
    );
    let mut selected = Vec::new();
    for (pid, p) in system.processes() {
        if let Some(image) = p.exe()
            && let Ok(image) = dunce::canonicalize(image)
            && (packages.iter().any(|dir| image.starts_with(dir))
                || image.parent() == Some(runtime)
                || (cfg!(windows)
                    && image
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("pty-host-"))))
        {
            selected.push((*pid, image));
        }
    }
    let pids: Vec<_> = selected.iter().map(|(pid, _)| *pid).collect();
    if !pids.is_empty() {
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            images.with_cmd(UpdateKind::Always),
        );
    }
    let mut entries = Vec::new();
    for (pid, image) in selected {
        if let Some(p) = system.process(pid)
            && p.exe().and_then(|p| dunce::canonicalize(p).ok()).as_ref() == Some(&image)
        {
            entries.push(Running {
                #[cfg(windows)]
                pid: pid.as_u32(),
                image,
                args: p.cmd().iter().skip(1).cloned().collect(),
            });
        }
    }
    Ok(entries)
}

pub(crate) async fn handoff(process: &Running, runtime: &Path) -> Result<()> {
    use corvid_client::ControlEndpoint;
    let runtime = process
        .option("--runtime-dir")
        .map(Path::new)
        .unwrap_or(runtime);
    // Correlate the package image with the actual server on this endpoint.
    #[cfg(windows)]
    let image = crate::platform::windows::daemon_image(runtime).await?;
    #[cfg(unix)]
    let image = {
        use corvid_protocol::unix::{RuntimeDir, SocketRole, peer_pid, process_image_path};
        let socket = RuntimeDir::open(runtime)?
            .connect(SocketRole::Control)
            .await?;
        process_image_path(peer_pid(&socket)?)?
    };
    ensure!(
        dunce::canonicalize(image)? == process.image,
        "daemon image changed"
    );
    let endpoint = ControlEndpoint::Local(runtime.to_owned());
    let link = endpoint.interactive(Vec::new()).await?;
    let session = link.session();
    if let Some(version) = session.daemon_version.as_deref()
        && corvid_update::version(version)? > corvid_update::version(env!("CARGO_PKG_VERSION"))?
    {
        return Ok(());
    }
    let host = session.host_id.parse()?;
    let epoch = session.server_epoch.parse()?;
    drop(link);
    #[cfg(windows)]
    crate::platform::windows::desktop_handoff(runtime, host, epoch).await?;
    #[cfg(unix)]
    crate::platform::unix::desktop_handoff(runtime, host, epoch).await?;
    let link = endpoint.interactive(Vec::new()).await?;
    let replacement = link.session();
    ensure!(
        replacement.host_id == host.to_string()
            && replacement.server_epoch != epoch.to_string()
            && matches!(
                corvid_protocol::evaluate_compatibility(
                    env!("CARGO_PKG_VERSION"),
                    corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION,
                    replacement,
                ),
                corvid_protocol::CompatibilityStatus::CompatibleCurrent
            ),
        "daemon replacement did not confirm a compatible current version"
    );
    Ok(())
}

pub(crate) async fn monitor(process: &Running, executable: &Path) -> Result<()> {
    let Some(state) = process.option("--state-dir").map(Path::new) else {
        return Ok(());
    };
    let scope = corvid_companion::monitor::discover(state)?
        .into_iter()
        .find(|s| s.state == state);
    if let Some(scope) = scope {
        scope.refresh_running(executable).await?;
    }
    Ok(())
}

pub(crate) async fn deck(process: &Running, executable: &Path) -> Result<()> {
    if process
        .args
        .iter()
        .any(|a| a == "--companion-service" || a == "--refresh-running")
    {
        return Ok(());
    }
    let binary = corvid_update::layout::agent_deck_executable(executable)?;
    let mut command = async_process::Command::new(binary);
    command.arg("--refresh-running");
    for option in [
        "--state-dir",
        "--pipe-instance",
        "--socket-dir",
        "--socket-name",
    ] {
        if let Some(value) = process.option(option) {
            command.arg(option).arg(value);
        }
    }
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let status = command.status().await?;
    ensure!(
        status.success(),
        "running Agent Deck could not be refreshed"
    );
    Ok(())
}

#[cfg(windows)]
pub(crate) async fn legacy_desktop(
    process: &Running,
    package: &Path,
    executable: &Path,
) -> Result<()> {
    if process.image != package.join("corvid-desktop.exe") {
        return Ok(());
    }
    let (args, remainder) = process.args.as_chunks::<2>();
    if !remainder.is_empty()
        || !args.iter().all(|pair| {
            matches!(
                pair[0].to_str(),
                Some("--state-dir" | "--pipe-instance" | "--ssh-alias" | "--wsl-distribution")
            )
        })
    {
        return Ok(());
    }
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(package.join("package.json"))?)?;
    if metadata["update_protocol"].as_u64().is_some() {
        return Ok(());
    }
    corvid_agent_deck::lifecycle::close_legacy_desktop(process.pid, &process.image).await?;
    let installed = corvid_update::Installed {
        executable: executable.to_owned(),
        message: String::new(),
    };
    // The replacement restores saved windows. An explicit SSH destination would
    // select only one of them.
    let mut args = Vec::new();
    for option in ["--state-dir", "--pipe-instance"] {
        if let Some(value) = process.option(option) {
            args.extend([OsString::from(option), value.to_owned()]);
        }
    }
    corvid_async::task::spawn_blocking(move || installed.start_desktop_with_args(args)).await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Running;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn running(args: &[&str]) -> Running {
        Running {
            #[cfg(windows)]
            pid: 1,
            image: PathBuf::from("/usr/bin/corvid"),
            args: args.iter().map(OsString::from).collect(),
        }
    }

    #[test]
    fn recognizes_daemon_and_monitor_with_global_runtime_dir_flags() {
        let daemon = running(&["--runtime-dir", "/tmp/rt", "daemon", "--autostarted"]);
        assert!(daemon.daemon());
        assert_eq!(
            daemon.option("--runtime-dir").and_then(|v| v.to_str()),
            Some("/tmp/rt")
        );

        let daemon_eq = running(&["--runtime-dir=/tmp/rt2", "daemon", "--autostarted"]);
        assert!(daemon_eq.daemon());
        assert_eq!(
            daemon_eq.option("--runtime-dir").and_then(|v| v.to_str()),
            Some("/tmp/rt2")
        );

        let monitor = running(&[
            "--runtime-dir",
            "/tmp/rt",
            "companion",
            "run",
            "--state-dir",
            "/tmp/state",
        ]);
        assert!(monitor.monitor());
    }
}
