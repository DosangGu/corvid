#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod cli;
mod daemon;
mod platform;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use cli::{
    hub as hub_cli, mcp as mcp_cli, plugin as plugin_cli, snapshots as snapshots_cli, update,
    workspace as workspace_cli,
};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use daemon::retirement;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use daemon::{bootstrap as daemon_bootstrap, retirement};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use platform::unix as linux;
#[cfg(windows)]
use platform::windows;

use std::future::Future;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) use corvid_client::runtime_path;

#[derive(Parser)]
#[command(
    name = "corvid",
    version,
    about = "Terminal multiplexer with extensible workspaces"
)]
#[command(
    before_help = "Workspace quick start:\n  corvid                Start or return to the last workspace\n  corvid list           List workspace names and IDs\n  corvid attach review  Open an existing workspace\n  corvid new review     Create a workspace in the current directory\n"
)]
struct Options {
    /// Override the private directory containing daemon sockets.
    #[arg(long, global = true)]
    runtime_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List workspace names and IDs.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    List,
    /// Create a workspace in the current directory and open its first terminal.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    New {
        /// Name of the workspace to create.
        name: String,
    },
    /// Restore the saved session in each empty pane, without attaching.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Restore {
        #[arg(long)]
        workspace: Uuid,
        #[arg(long)]
        pane: Option<Uuid>,
        /// Inspect saved sessions and restore outcomes without starting programs.
        #[arg(long, conflicts_with = "retry")]
        inspect: bool,
        /// Retry failed panes as well as restoring available sessions.
        #[arg(long)]
        retry: bool,
    },
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[command(hide = true)]
    DesktopHandoff {
        #[arg(long)]
        host: Uuid,
        #[arg(long)]
        epoch: Uuid,
    },
    /// Finish activation using the package surrounding this executable.
    #[command(hide = true)]
    FinishUpdate {
        #[arg(long)]
        retry: bool,
    },
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    ReplaceMacosBundle {
        #[arg(long)]
        caller: i32,
    },
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    PublishMacosDesktop {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        app: PathBuf,
    },
    /// Check for or install a GitHub release.
    Update(update::Options),
    /// Query or subscribe to the local Corvid Hub (JSON/NDJSON plugin bridge).
    Hub(hub_cli::Options),
    /// Run the unified Corvid MCP gateway or manage AI CLI integrations.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Mcp(mcp_cli::Options),
    /// List, install, enable, disable, or remove Corvid plugins.
    Plugin(plugin_cli::Options),
    /// Inspect or configure opt-in cold scrollback snapshot persistence.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Snapshots(snapshots_cli::Options),
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[command(flatten)]
    Platform(cli::PlatformCommand),
}

/// Start the daemon for this runtime using the same executable as the caller.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub async fn ensure_local_daemon(runtime: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        linux::ensure(runtime).await
    }
    #[cfg(windows)]
    {
        windows::ensure_local_daemon(runtime).await
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use daemon_bootstrap::{DaemonExecutableMissing, daemon_is_installed, install_local_daemon};

/// Resolve the local daemon independently of the client executable.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn local_daemon_executable() -> Result<PathBuf> {
    daemon_bootstrap::find()?.ok_or_else(|| DaemonExecutableMissing.into())
}

/// Resolve the local daemon for an upgrade, requiring at least this client's version.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn local_daemon_executable_for_upgrade() -> Result<PathBuf> {
    daemon_bootstrap::find_for_upgrade()?.ok_or_else(|| DaemonExecutableMissing.into())
}

/// Replace an automatically started daemon while preserving its hosted terminals.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub async fn upgrade_local_daemon(runtime: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        linux::upgrade(runtime).await
    }
    #[cfg(windows)]
    {
        windows::upgrade_local_daemon(runtime, true).await
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn leading_subcommand(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Option<String> {
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let text = arg.to_str()?;
        if text == "--" {
            return iter.next().and_then(|next| next.into_string().ok());
        }
        if text == "--runtime-dir" {
            let _ = iter.next()?;
            continue;
        }
        if text.starts_with("--runtime-dir=") {
            continue;
        }
        if text.starts_with('-') {
            return None;
        }
        return Some(text.to_owned());
    }
    None
}

/// Dispatch daemon subprocesses before opening a GUI.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn run_daemon_helper() -> Option<ExitCode> {
    if let Some(code) = daemon_bootstrap::terminal_host_helper() {
        return Some(code);
    }

    match leading_subcommand(std::env::args_os())?.as_str() {
        "daemon" | "desktop-handoff" => Some(run()),
        _ => None,
    }
}

pub fn run() -> ExitCode {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if let Some(code) = daemon_bootstrap::terminal_host_helper() {
        return code;
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let started = Instant::now();
    let options = Options::parse();
    if (options.command.is_none()
        || leading_subcommand(std::env::args_os()).as_deref() == Some("attach"))
        && let Ok(Some(installation)) = corvid_update::Installation::detect()
        && let Err(error) = installation.resume_retirement()
    {
        eprintln!("Could not resume Corvid cleanup: {error:#}");
    }
    let daemon_runtime = options.runtime_dir;
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let desktop_handoff = matches!(options.command, Some(Command::DesktopHandoff { .. }));
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let desktop_handoff = false;

    let result = match options.command {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::List) => execute(move || workspace_cli::list(daemon_runtime)),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::New { name }) => execute(move || workspace_cli::create(daemon_runtime, name)),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::Restore {
            workspace,
            pane,
            inspect,
            retry,
        }) => execute(move || async move {
            use corvid_protocol::wire::{PaneRestoreStatus, RestoreWorkspace, SessionRestoreMode};
            let runtime = runtime_path(daemon_runtime)?;
            daemon_bootstrap::ensure_cli(&runtime).await?;
            let endpoint = corvid_client::ControlEndpoint::Local(runtime);
            let mut connection = endpoint.interactive(Vec::new()).await?;
            let mode = if inspect {
                SessionRestoreMode::Inspect
            } else if retry {
                SessionRestoreMode::Retry
            } else {
                SessionRestoreMode::Resume
            };
            let result = connection
                .restore_workspace(RestoreWorkspace {
                    workspace_id: workspace.to_string(),
                    pane_id: pane.map(|pane| pane.to_string()),
                    mode: mode as i32,
                })
                .await?;
            let mut failed = false;
            for pane in result.panes {
                let status = pane.status();
                failed |= status == PaneRestoreStatus::Failed;
                let location = pane.location.context("missing restored pane")?;
                let resume_label = pane.resume_info.as_ref().map_or_else(String::new, |info| {
                    let program = corvid_core::layout::clean_title(&info.program);
                    if program.is_empty() {
                        String::new()
                    } else if let Some(plugin) = info
                        .source_plugin_id
                        .as_deref()
                        .map(corvid_core::layout::clean_title)
                        .filter(|s| !s.is_empty())
                    {
                        format!(" ({program}, {plugin})")
                    } else if info.osc_7577 {
                        format!(" ({program}, osc7577)")
                    } else {
                        format!(" ({program})")
                    }
                });
                println!(
                    "{}: {:?}{}{}",
                    location.pane_id,
                    status,
                    resume_label,
                    pane.error.map_or_else(String::new, |error| format!(
                        " — {}: {}",
                        error.code, error.message
                    ))
                );
            }
            Ok(u32::from(failed))
        }),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::DesktopHandoff { host, epoch }) => execute(move || async move {
            let runtime = runtime_path(daemon_runtime)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            linux::desktop_handoff(&runtime, host, epoch).await?;
            #[cfg(windows)]
            windows::desktop_handoff(&runtime, host, epoch).await?;
            Ok(0)
        }),
        Some(Command::FinishUpdate { retry }) => execute(move || retirement::run(retry)),
        #[cfg(target_os = "macos")]
        Some(Command::ReplaceMacosBundle { caller }) => {
            corvid_update::macos::replace_from_installer(caller)
        }
        #[cfg(target_os = "macos")]
        Some(Command::PublishMacosDesktop { root, app }) => {
            corvid_update::macos::publish_managed(&root, &app)
        }
        Some(Command::Update(options)) => update::run(options),
        Some(Command::Hub(options)) => hub_cli::run(options),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::Mcp(options)) => mcp_cli::run(options, daemon_runtime),
        Some(Command::Plugin(options)) => plugin_cli::run(options),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::Snapshots(options)) => snapshots_cli::run(options, daemon_runtime),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::Platform(command)) => cli::dispatch(command, daemon_runtime, started),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        None => execute(move || linux::start(daemon_runtime)),
        #[cfg(windows)]
        None => execute(move || windows::start(daemon_runtime)),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) if desktop_handoff => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("corvid: {}", format_cli_error(&error));
            ExitCode::FAILURE
        }
    }
}

fn format_cli_error(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if cause.is::<DaemonExecutableMissing>() {
            return "The Corvid daemon is missing. Run corvid from a terminal to install it."
                .to_owned();
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(exited) = cause.downcast_ref::<corvid_client::DaemonStartupExited>() {
            return format!(
                "Corvid daemon exited during startup ({}); run corvid daemon in the foreground for details",
                exited.exit_code
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(restore) = cause.downcast_ref::<corvid_client::ViewRestoreFailed>() {
            return format!(
                "Cannot restore the TUI view; use corvid attach --workspace ID --tab ID --pane ID to select a view: {:#}",
                restore.cause()
            );
        }
        if cause.is::<corvid_protocol::paths::RuntimeDirectoryUnavailable>() {
            return "set XDG_RUNTIME_DIR or --runtime-dir".to_owned();
        }
        if let Some(fault) = cause.downcast_ref::<corvid_protocol::ProtocolFault>() {
            match fault.code.as_str() {
                "NoTerminal" => {
                    return format!("{fault} (use corvid attach --new to start a terminal)");
                }
                "RelayUnavailable" => {
                    return format!("{fault} (install corvid on the remote command PATH)");
                }
                _ => {}
            }
        }
    }
    format!("{error:#}")
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run_compio(run: impl Future<Output = Result<()>>) -> Result<u32> {
    compio::runtime::Runtime::new()?.block_on(run)?;
    Ok(0)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn compio_ping(runtime_dir: Option<PathBuf>) -> Result<u32> {
    let runtime = corvid_client::runtime_path(runtime_dir)?;
    let code = run_compio(corvid_client::compio_ping(&runtime))?;
    println!("pong");
    Ok(code)
}

fn execute<F, R>(start: F) -> Result<u32>
where
    F: FnOnce() -> R + Send + 'static,
    R: Future<Output = Result<u32>>,
{
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("corvid-cli".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || corvid_async::task::block_on(start())?)?
            .join()
            .map_err(|_| anyhow::anyhow!("Corvid CLI worker panicked"))?
    }
    #[cfg(not(windows))]
    corvid_async::task::block_on(start())?
}

#[cfg(test)]
mod tests {
    use super::format_cli_error;

    #[test]
    fn formats_cli_hints_for_structured_errors_and_faults() {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let missing = anyhow::Error::from(super::DaemonExecutableMissing)
                .context("starting local daemon");
            let formatted = format_cli_error(&missing);
            assert!(formatted.starts_with("The Corvid daemon is missing."));
            assert!(formatted.contains("Run corvid from a terminal to install it."));
            assert!(
                super::DaemonExecutableMissing
                    .to_string()
                    .starts_with("The Corvid daemon is missing.")
            );

            let exited = anyhow::Error::from(corvid_client::DaemonStartupExited { exit_code: 42 })
                .context("starting daemon");
            assert_eq!(
                format_cli_error(&exited),
                "Corvid daemon exited during startup (42); run corvid daemon in the foreground for details"
            );

            let restore_failed = anyhow::Error::from(corvid_client::ViewRestoreFailed::new(
                anyhow::anyhow!("pane missing"),
            ))
            .context("restoring session");
            let formatted_restore = format_cli_error(&restore_failed);
            assert!(formatted_restore.contains(
                "Cannot restore the TUI view; use corvid attach --workspace ID --tab ID --pane ID to select a view"
            ));
            assert!(formatted_restore.contains("pane missing"));
        }

        let runtime_missing =
            anyhow::Error::from(corvid_protocol::paths::RuntimeDirectoryUnavailable)
                .context("resolving runtime");
        assert_eq!(
            format_cli_error(&runtime_missing),
            "set XDG_RUNTIME_DIR or --runtime-dir"
        );

        let no_terminal = anyhow::Error::from(corvid_protocol::ProtocolFault::new(
            "NoTerminal",
            "no terminal is running in this pane",
        ));
        assert!(format_cli_error(&no_terminal).contains("use corvid attach --new"));

        let relay_missing = anyhow::Error::from(corvid_protocol::ProtocolFault::new(
            "RelayUnavailable",
            "Corvid is not installed on the remote host",
        ));
        assert!(
            format_cli_error(&relay_missing).contains("install corvid on the remote command PATH")
        );
    }
}
