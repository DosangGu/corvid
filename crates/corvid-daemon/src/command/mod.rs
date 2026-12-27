//! Process entry points shared by corvidd and the legacy Corvid CLI.

#[doc(hidden)]
pub mod mcp_cli;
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

/// Serve a runtime with an explicit startup [`crate::AutoRestorePolicy`].
pub fn run_foreground_with_policy(
    runtime: &Path,
    state: &Path,
    autostarted: bool,
    auto_restore: crate::AutoRestorePolicy,
) -> Result<()> {
    run_foreground_with_options(
        runtime,
        state,
        autostarted,
        auto_restore,
        crate::ColdSnapshotBootOverride::from_env(),
    )
}

/// Serve a runtime with explicit startup policies.
pub fn run_foreground_with_options(
    runtime: &Path,
    state: &Path,
    autostarted: bool,
    auto_restore: crate::AutoRestorePolicy,
    cold_snapshots: crate::ColdSnapshotBootOverride,
) -> Result<()> {
    let executor = compio::runtime::Runtime::new()?;
    executor.block_on(async {
        let (stop, stopped) = corvid_async::oneshot::channel::<()>();
        let daemon = crate::serve_daemon(
            runtime,
            state,
            autostarted,
            auto_restore,
            cold_snapshots,
            async move {
                let _ = stopped.await;
            },
        );
        let mut daemon = std::pin::pin!(daemon);
        let signal = async {
            #[cfg(unix)]
            corvid_async::select! {
                result = corvid_async::signal::signal(corvid_async::signal::UnixSignal::Term) => result,
                result = corvid_async::signal::ctrl_c() => result,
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
