#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod cli;
mod daemon;
mod platform;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use cli::{companion, hub as hub_cli, plugin as plugin_cli, update, workspace as workspace_cli};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use daemon::retirement;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use daemon::{bootstrap as daemon_bootstrap, retirement};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use platform::unix as linux;
#[cfg(windows)]
use platform::windows;

use std::future::Future;
use std::io::{self, BufRead, Read};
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
    about = "Terminal multiplexer with coding-agent integrations"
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
    /// Restore the saved agent conversation in each empty pane, without attaching.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Restore {
        #[arg(long)]
        workspace: Uuid,
        #[arg(long)]
        pane: Option<Uuid>,
        /// Inspect saved sessions and restore outcomes without starting agents.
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
    /// List, install, enable, disable, or remove Corvid plugins.
    Plugin(plugin_cli::Options),
    /// Run or use the local controller companion.
    Companion(companion::Options),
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

/// Start the UI-independent companion for a connection whose host was verified.
pub async fn monitor_agent_host(
    state: &Path,
    endpoint: &corvid_client::ControlEndpoint,
    host: Uuid,
    instance: &str,
) -> Result<()> {
    let scope = corvid_companion::monitor::Scope::prepare(state, endpoint, host, instance)?;
    scope.configure(endpoint)?;
    scope.ensure_running(&monitor_executable()?).await
}

pub fn monitor_executable() -> Result<PathBuf> {
    corvid_update::layout::local_daemon_executable(&std::env::current_exe()?)
}

async fn attach_monitored(runtime: &Path, options: corvid_client::AttachOptions) -> Result<u32> {
    corvid_client::check_tty()?;
    if std::env::var_os("CORVID_AGENT_MONITOR").is_some_and(|value| value == "0") {
        return corvid_client::attach(runtime, options).await;
    }
    let endpoint = corvid_client::ControlEndpoint::Local(runtime.to_owned());
    let monitor = corvid_async::task::spawn(async move {
        let host = endpoint.host().await?;
        monitor_agent_host(
            &companion::companion_state(None)?,
            &endpoint,
            Uuid::parse_str(&host.host_id)?,
            "main",
        )
        .await
    });
    let result = corvid_client::attach(runtime, options).await;
    if monitor.is_finished() {
        if let Err(error) = monitor.await.unwrap_or_else(|error| Err(error.into())) {
            // Report after restoring the TTY, never into the active terminal's render stream.
            eprintln!("corvid: agent monitor unavailable: {error:#}");
        }
    } else {
        monitor.abort();
    }
    result
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use daemon_bootstrap::{DaemonExecutableMissing, daemon_is_installed, install_local_daemon};

/// Resolve the local daemon independently of the client executable.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn local_daemon_executable() -> Result<PathBuf> {
    daemon_bootstrap::find()?.ok_or_else(|| DaemonExecutableMissing.into())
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

/// Dispatch daemon subprocesses and Linux agent helpers before opening a GUI.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn run_daemon_helper() -> Option<ExitCode> {
    if let Some(code) = daemon_bootstrap::legacy_helper() {
        return Some(code);
    }

    match leading_subcommand(std::env::args_os())?.as_str() {
        "daemon" | "desktop-handoff" | "companion" => Some(run()),
        _ => None,
    }
}

pub fn run() -> ExitCode {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if let Some(code) = daemon_bootstrap::legacy_helper() {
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
            use corvid_protocol::wire::{AgentRestoreMode, PaneRestoreStatus, RestoreWorkspace};
            let runtime = runtime_path(daemon_runtime)?;
            daemon_bootstrap::ensure_cli(&runtime).await?;
            let endpoint = corvid_client::ControlEndpoint::Local(runtime);
            let mut connection = endpoint
                .interactive(vec![corvid_protocol::RESTORE_AGENTS_CAPABILITY.into()])
                .await?;
            let mode = if inspect {
                AgentRestoreMode::Inspect
            } else if retry {
                AgentRestoreMode::Retry
            } else {
                AgentRestoreMode::Resume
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
        Some(Command::Plugin(options)) => plugin_cli::run(options),
        Some(Command::Companion(companion)) => companion::dispatch(companion, daemon_runtime),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Some(Command::Platform(command)) => cli::dispatch(command, daemon_runtime, started),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        None => execute(move || linux::start(daemon_runtime)),
        #[cfg(windows)]
        None => execute(move || windows::start(daemon_runtime)),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("corvid: {error:#}");
            ExitCode::FAILURE
        }
    }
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

fn read_pairing_code() -> Result<Uuid> {
    let mut input = String::new();
    io::stdin().lock().take(128).read_line(&mut input)?;
    Uuid::parse_str(input.trim()).context("invalid pairing code")
}
