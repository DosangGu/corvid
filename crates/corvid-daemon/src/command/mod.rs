//! Process entry points shared by corvidd and the legacy Corvid CLI.

#[doc(hidden)]
pub mod plugin_cli;

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;

/// Dispatch terminal hosts before parsing CLI options.
pub fn run_helper() -> Option<ExitCode> {
    let mut args = std::env::args_os();
    let _invoked_as = args.next()?;
    let command = args.next()?;

    if command == OsStr::new(crate::terminal::HOST_COMMAND) {
        return Some(match crate::terminal::run_helper(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("corvid terminal host: {error:#}");
                ExitCode::FAILURE
            }
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if command == OsStr::new(crate::terminal::HOST_ADOPT_COMMAND) {
        return Some(match crate::terminal::run_adopt_helper(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("corvid terminal host: {error:#}");
                ExitCode::FAILURE
            }
        });
    }

    None
}

/// Serve a runtime until it stops or receives an OS shutdown signal.
pub fn run_foreground(runtime: &Path, state: &Path, autostarted: bool) -> Result<()> {
    run_foreground_with_policy(
        runtime,
        state,
        autostarted,
        crate::AutoRestorePolicy::from_env(),
    )
}

/// Serve a runtime with an explicit startup [`crate::AutoRestorePolicy`].
pub fn run_foreground_with_policy(
    runtime: &Path,
    state: &Path,
    autostarted: bool,
    auto_restore: crate::AutoRestorePolicy,
) -> Result<()> {
    let executor = compio::runtime::Runtime::new()?;
    executor.block_on(async {
        let (stop, stopped) = corvid_async::oneshot::channel::<()>();
        let daemon = crate::serve_daemon(runtime, state, autostarted, auto_restore, async move {
            let _ = stopped.await;
        });
        let mut daemon = std::pin::pin!(daemon);
        let signal = async {
            #[cfg(unix)]
            corvid_async::select! {
                result = compio::signal::unix::signal(nix::libc::SIGTERM) => result,
                result = compio::signal::ctrl_c() => result,
            }
            #[cfg(windows)]
            compio::signal::ctrl_c().await
        };
        corvid_async::select! {
            biased;
            result = signal => {
                result?;
                drop(stop);
                daemon.await?;
            }
            result = &mut daemon => result?,
        }
        Ok(())
    })
}
