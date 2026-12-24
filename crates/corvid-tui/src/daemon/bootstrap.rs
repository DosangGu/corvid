use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use corvid_update::daemon;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn find() -> Result<Option<PathBuf>> {
    find_with_min_version(corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION)
}

pub(crate) fn find_for_upgrade() -> Result<Option<PathBuf>> {
    find_with_min_version(VERSION)
}

fn find_with_min_version(min_compatible_version: &str) -> Result<Option<PathBuf>> {
    if let Some(executable) = std::env::var_os("CORVID_DAEMON") {
        let executable = PathBuf::from(executable);
        ensure!(
            executable.is_absolute() && executable.is_file(),
            "CORVID_DAEMON must name an absolute path to a daemon executable"
        );
        return Ok(Some(executable));
    }
    let state = corvid_client::daemon_control::state_path(None)?;
    daemon::find_compatible(
        &std::env::current_exe()?,
        &state,
        min_compatible_version,
        VERSION,
    )
}

pub fn daemon_is_installed() -> Result<bool> {
    Ok(find()?.is_some())
}

fn install() -> Result<PathBuf> {
    daemon::install(&corvid_client::daemon_control::state_path(None)?, VERSION)
}

pub async fn install_local_daemon() -> Result<PathBuf> {
    corvid_async::task::spawn_blocking(install).await?
}

pub(crate) async fn ensure_cli(runtime: &Path) -> Result<()> {
    ensure_with_install(|| crate::ensure_local_daemon(runtime)).await
}

pub(crate) async fn ensure_with_install<F: Future<Output = Result<()>>>(
    mut ensure: impl FnMut() -> F,
) -> Result<()> {
    match ensure().await {
        Err(error) if error.is::<DaemonExecutableMissing>() => {
            require_cli_daemon().await?;
            ensure().await
        }
        result => result,
    }
}

#[derive(Debug)]
pub struct DaemonExecutableMissing;

impl fmt::Display for DaemonExecutableMissing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The Corvid daemon is missing.")
    }
}

impl std::error::Error for DaemonExecutableMissing {}

pub(crate) async fn require_cli_daemon() -> Result<()> {
    if find()?.is_none() {
        confirm_install()?;
        install_local_daemon().await?;
    }
    Ok(())
}

pub(crate) async fn require_cli_daemon_for_upgrade() -> Result<()> {
    if find_for_upgrade()?.is_none() {
        confirm_install()?;
        install_local_daemon().await?;
    }
    Ok(())
}

fn confirm_install() -> Result<()> {
    ensure!(
        io::stdin().is_terminal(),
        "The Corvid daemon is missing. Install it from an interactive terminal or use the complete release package."
    );
    eprint!("Download and install Corvid daemon v{VERSION} from GitHub Releases? [y/N] ");
    io::stderr().flush()?;
    let mut decision = String::new();
    use std::io::BufRead;
    io::stdin().lock().read_line(&mut decision)?;
    ensure!(
        matches!(decision.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        "Corvid daemon setup canceled"
    );
    eprintln!("Downloading Corvid daemon v{VERSION}…");
    Ok(())
}

pub(crate) fn foreground(
    runtime: &Path,
    state: &Path,
    autostarted: bool,
    no_auto_restore: bool,
    persist_snapshots: bool,
    no_persist_snapshots: bool,
) -> Result<u32> {
    let mut args = vec![
        OsString::from("daemon"),
        OsString::from("--runtime-dir"),
        runtime.as_os_str().to_owned(),
        OsString::from("--state-dir"),
        state.as_os_str().to_owned(),
    ];
    if autostarted {
        args.push("--autostarted".into());
    }
    if no_auto_restore {
        args.push("--no-auto-restore".into());
    }
    if persist_snapshots {
        args.push("--persist-snapshots".into());
    }
    if no_persist_snapshots {
        args.push("--no-persist-snapshots".into());
    }
    forward_cli(args)
}

pub(crate) fn forward_cli(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<u32> {
    let executable = match find()? {
        Some(executable) => executable,
        None => {
            confirm_install()?;
            install()?
        }
    };
    let mut command = Command::new(executable);
    command.args(args);
    forward(command)
}

pub(crate) fn terminal_host_helper() -> Option<ExitCode> {
    if crate::leading_subcommand(std::env::args_os()).as_deref() != Some("terminal-host") {
        return None;
    }

    let args = std::env::args_os().skip(1);
    let result = crate::local_daemon_executable().and_then(|path| {
        let mut command = Command::new(path);
        command.args(args);
        forward(command)
    });
    Some(match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("corvid: {error:#}");
            ExitCode::FAILURE
        }
    })
}

#[cfg(unix)]
fn forward(mut command: Command) -> Result<u32> {
    use std::os::unix::process::CommandExt;

    Err(command.exec()).context("starting the standalone Corvid daemon")
}

#[cfg(windows)]
fn forward(mut command: Command) -> Result<u32> {
    use std::mem::size_of_val;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    let handle = unsafe { CreateJobObjectW(null(), null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error()).context("creating the daemon foreground job");
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    let configured = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    };
    if configured == 0 {
        return Err(io::Error::last_os_error()).context("configuring the daemon foreground job");
    }

    let mut child = command
        .spawn()
        .context("starting the standalone Corvid daemon")?;
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1) as u32);
        }
        let error = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("assigning the daemon to its foreground job");
    }
    let _ctrl_c_guard = ConsoleCtrlCGuard::install();
    Ok(child.wait()?.code().unwrap_or(1) as u32)
}

#[cfg(windows)]
fn should_ignore_console_ctrl(ctrl_type: u32) -> bool {
    ctrl_type == windows_sys::Win32::System::Console::CTRL_C_EVENT
}

#[cfg(windows)]
unsafe extern "system" fn ignore_ctrl_c_handler(ctrl_type: u32) -> windows_sys::core::BOOL {
    windows_sys::core::BOOL::from(should_ignore_console_ctrl(ctrl_type))
}

#[cfg(windows)]
struct ConsoleCtrlCGuard {
    registered: bool,
}

#[cfg(windows)]
impl ConsoleCtrlCGuard {
    fn install() -> Self {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

        // Custom console handlers are not inherited by child processes, so corvidd.exe
        // still handles CTRL_C_EVENT gracefully while corvid.exe waits for it to exit.
        let registered = unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl_c_handler), 1) } != 0;
        Self { registered }
    }
}

#[cfg(windows)]
impl Drop for ConsoleCtrlCGuard {
    fn drop(&mut self) {
        if self.registered {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

            unsafe {
                SetConsoleCtrlHandler(Some(ignore_ctrl_c_handler), 0);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT};

    use super::*;

    #[test]
    fn console_ctrl_guard_ignores_only_ctrl_c() {
        assert!(should_ignore_console_ctrl(CTRL_C_EVENT));
        assert!(!should_ignore_console_ctrl(CTRL_BREAK_EVENT));
        assert!(!should_ignore_console_ctrl(CTRL_CLOSE_EVENT));
    }

    #[test]
    fn console_ctrl_guard_installs_and_drops_cleanly() {
        let guard = ConsoleCtrlCGuard::install();
        drop(guard);
    }
}
