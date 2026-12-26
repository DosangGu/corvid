#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod command;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod plugins;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod process;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod programs;
mod runtime;
mod server;
mod sync;
pub mod terminal;
mod workspaces;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::future::Future;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::runtime::executor::PeerTasks;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use anyhow::{Context, Result};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::COMMAND_TIMEOUT;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::unix::{RuntimeDir, SocketRole};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::runtime::identity::Identity;
#[cfg(windows)]
use crate::runtime::windows::serve_daemon;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::runtime::{handoff, platform, upgrade};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::server::{control, tui};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::sync::metadata;
use crate::sync::publication::MAX_WATCHES;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::workspaces::Workspaces;

#[cfg(windows)]
pub use runtime::windows::{run, run_with_options};
pub use sync::cold_snapshots::ColdSnapshotBootOverride;

/// Startup policy controlling automatic restoration of saved empty panes when
/// the daemon starts without retaining live terminals (e.g. after a crash or OS reboot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutoRestorePolicy {
    /// Auto-restore eligible empty panes with authenticated OSC 7577 records at daemon startup.
    #[default]
    Osc7577,
    /// Do not auto-restore panes on daemon startup (clients still offer on-demand attach recovery).
    Off,
}

impl AutoRestorePolicy {
    /// Parses a `CORVID_AUTO_RESTORE` value.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" => Some(Self::Off),
            "1" | "true" | "on" | "all" | "osc7577" => Some(Self::Osc7577),
            _ => None,
        }
    }

    /// Reads the startup auto-restore policy from `CORVID_AUTO_RESTORE`, defaulting to [`Self::Osc7577`].
    pub fn from_env() -> Self {
        std::env::var("CORVID_AUTO_RESTORE")
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

/// Run the daemon on the current Compio runtime with an explicit [`AutoRestorePolicy`].
pub async fn run_native_with_policy(
    runtime_path: &std::path::Path,
    state_path: &std::path::Path,
    autostarted: bool,
    auto_restore: AutoRestorePolicy,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    run_native_with_options(
        runtime_path,
        state_path,
        autostarted,
        auto_restore,
        ColdSnapshotBootOverride::from_env(),
        shutdown,
    )
    .await
}

/// Run the daemon on the current Compio runtime with explicit startup policies.
pub async fn run_native_with_options(
    runtime_path: &std::path::Path,
    state_path: &std::path::Path,
    autostarted: bool,
    auto_restore: AutoRestorePolicy,
    cold_snapshots: ColdSnapshotBootOverride,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    serve_daemon(
        runtime_path,
        state_path,
        autostarted,
        auto_restore,
        cold_snapshots,
        shutdown,
    )
    .await
}

// Keep room for ordinary requests when the snapshot watch limit is full.
const MAX_CONTROL_CONNECTIONS: usize = MAX_WATCHES + 8;
const MAX_TUI_CONNECTIONS: usize = 8;

pub(crate) fn non_default_runtime_dir(runtime_path: &Path) -> Option<std::path::PathBuf> {
    if std::env::var_os("CORVID_RUNTIME_DIR").is_some() {
        return Some(runtime_path.to_path_buf());
    }
    match corvid_protocol::paths::daemon_runtime(None) {
        Ok(corvid_protocol::paths::DaemonRuntime::Default(default))
            if default.path() == runtime_path =>
        {
            None
        }
        _ => Some(runtime_path.to_path_buf()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub async fn run(
    runtime_path: &Path,
    state_path: &Path,
    autostarted: bool,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    return runtime::executor::run(runtime_path, state_path, autostarted, shutdown).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve_daemon(
    runtime_path: &Path,
    state_path: &Path,
    autostarted: bool,
    auto_restore: AutoRestorePolicy,
    cold_snapshots: ColdSnapshotBootOverride,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let runtime = RuntimeDir::create(runtime_path)?;
    let instance = runtime.lock_instance()?;
    let state = RuntimeDir::create_all(state_path)?;
    let identity = Arc::new(Identity::load(&state)?);
    let lock = state.lock_storage()?;
    let (metadata, updates, saver) = metadata::start(state, lock)?;
    let control_socket = platform::bind(&instance, SocketRole::Control).await?;
    let client_socket = platform::bind(&instance, SocketRole::Client).await?;
    let upgrade_socket = if autostarted {
        Some(platform::bind(&instance, SocketRole::Upgrade).await?)
    } else {
        None
    };
    let snapshot_manager = Arc::new(sync::cold_snapshots::ColdSnapshotManager::load(
        state_path,
        identity.host_id.clone(),
        cold_snapshots,
    )?);
    let valid_panes: std::collections::HashSet<uuid::Uuid> = updates
        .layout()
        .locations()
        .map(|location| location.pane)
        .collect();
    snapshot_manager.gc_on_startup(&valid_panes);
    let workspaces =
        Workspaces::new_with_cold_snapshots(updates, Some(Arc::clone(&snapshot_manager)))
            .with_pty_context(
                identity.host_id.clone(),
                non_default_runtime_dir(runtime_path),
            );
    let workspaces = if autostarted {
        workspaces.enable_terminal_hosts(runtime.path())?
    } else {
        workspaces
    };
    let workspaces = Arc::new(workspaces);
    if autostarted {
        handoff::recover(runtime.path(), &identity, &workspaces).await?;
    }
    let plugins = plugins::DaemonPlugins::start(
        runtime.path(),
        state_path,
        &identity,
        metadata.clone(),
        Arc::clone(&workspaces),
    )
    .await;
    let mut auto_restore_task = (auto_restore != AutoRestorePolicy::Off).then(|| {
        let workspaces = Arc::clone(&workspaces);
        let metadata = metadata.clone();
        crate::runtime::executor::spawn(async move {
            workspaces
                .auto_restore_on_startup(auto_restore, metadata)
                .await;
        })
    });
    let snapshot_loop = workspaces.spawn_cold_snapshot_loop();
    let mut controls = PeerTasks::new();
    let mut clients = PeerTasks::new();
    let incoming_upgrade = upgrade::listen(upgrade_socket.as_ref(), &identity);
    corvid_async::pin!(incoming_upgrade);
    corvid_async::pin!(shutdown);

    // Keep each accept alive across unrelated events. Dropping a completion
    // operation can discard the peer it has already accepted.
    let mut incoming_control = std::pin::pin!(control_socket.accept());
    let mut incoming_client = std::pin::pin!(client_socket.accept());
    let mut preserving_terminals = false;

    loop {
        corvid_async::select! {
            () = &mut shutdown => break,
            _ = controls.join_next() if !controls.is_empty() => {}
            _ = clients.join_next() if !clients.is_empty() => {}
            request = &mut incoming_upgrade => {
                if let Some(task) = auto_restore_task.take() {
                    task.cancel().await;
                }
                let preserve = request.preserve_terminals;
                let prepare = async {
                    handoff::prepare(runtime.path(), &identity, &workspaces, metadata.clone(), &mut clients, preserve).await
                };
                if request.respond(state_path, prepare).await.unwrap_or(false) {
                    preserving_terminals = preserve;
                    break;
                }
                let _ = handoff::cancel(runtime.path(), &identity, &workspaces).await;
                incoming_upgrade.set(upgrade::listen(upgrade_socket.as_ref(), &identity));
            }
            peer = &mut incoming_control => {
                incoming_control.set(control_socket.accept());
                match peer {
                    Ok(Some(stream)) if controls.len() < MAX_CONTROL_CONNECTIONS => {
                        let identity = Arc::clone(&identity);
                        let metadata = metadata.clone();
                        let workspaces = Arc::clone(&workspaces);
                        controls.spawn(async move { control::serve(stream, &identity, &metadata, &workspaces).await });
                    }
                    Ok(_) => {}
                    Err(_) => crate::runtime::executor::time::sleep(Duration::from_millis(25)).await,
                }
            },
            peer = &mut incoming_client => {
                incoming_client.set(client_socket.accept());
                match peer {
                    Ok(Some(stream)) if clients.len() < MAX_TUI_CONNECTIONS => {
                        let identity = Arc::clone(&identity);
                        let workspaces = Arc::clone(&workspaces);
                        clients.spawn(async move { tui::serve(stream, &identity, &workspaces).await });
                    }
                    Ok(_) => {}
                    Err(_) => crate::runtime::executor::time::sleep(Duration::from_millis(25)).await,
                }
            }
        }
    }
    snapshot_loop.cancel().await;
    if let Some(task) = auto_restore_task.take() {
        task.cancel().await;
    }
    if let Some(plugins) = plugins {
        plugins.shutdown().await;
    }
    crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, controls.shutdown())
        .await
        .context("control peer shutdown timed out")?;
    crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, clients.shutdown())
        .await
        .context("client peer shutdown timed out")?;
    if !preserving_terminals && snapshot_manager.is_enabled() {
        workspaces
            .flush_cold_snapshots(sync::cold_snapshots::SHUTDOWN_FLUSH_TIMEOUT)
            .await;
    }
    workspaces.shutdown().await?;
    drop(workspaces);
    crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, saver.finish())
        .await
        .context("metadata save shutdown timed out")??;
    Ok(())
}
