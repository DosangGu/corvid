use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use corvid_protocol::COMMAND_TIMEOUT;
use corvid_protocol::windows::{DaemonPipe, StateDirectory};

use crate::runtime::executor::PeerTasks;
use crate::runtime::identity::Identity;
use crate::runtime::platform::Listener;
use crate::runtime::{handoff, upgrade};
use crate::server::{control, tui};
use crate::sync::metadata;
use crate::workspaces::Workspaces;
use crate::{MAX_CONTROL_CONNECTIONS, MAX_TUI_CONNECTIONS};

pub async fn run(
    runtime_path: &Path,
    state_path: &Path,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    run_with_options(runtime_path, state_path, false, shutdown).await
}

pub async fn run_with_options(
    runtime_path: &Path,
    state_path: &Path,
    autostarted: bool,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    return crate::runtime::executor::run_with_options(
        runtime_path,
        state_path,
        autostarted,
        crate::AutoRestorePolicy::from_env(),
        crate::ColdSnapshotBootOverride::from_env(),
        shutdown,
    )
    .await;
}

pub(crate) async fn serve_daemon(
    runtime_path: &Path,
    state_path: &Path,
    autostarted: bool,
    auto_restore: crate::AutoRestorePolicy,
    cold_snapshots: crate::ColdSnapshotBootOverride,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let runtime = StateDirectory::create_all(runtime_path)?;
    let _instance = runtime.lock_instance()?;
    let state = StateDirectory::create_all(state_path)?;
    let lock = state.lock_storage()?;
    let identity = Arc::new(Identity::load(&state)?);
    let control_pipe = Listener::bind(&runtime, DaemonPipe::Control)?;
    let client_pipe = Listener::bind(&runtime, DaemonPipe::Client)?;
    let (metadata, updates, saver) = metadata::start(state, lock)?;
    let snapshot_manager = Arc::new(crate::sync::cold_snapshots::ColdSnapshotManager::load(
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
                crate::non_default_runtime_dir(runtime_path),
            );
    let workspaces = if autostarted {
        workspaces.enable_terminal_hosts(runtime_path)?
    } else {
        workspaces
    };
    let workspaces = Arc::new(workspaces);
    if autostarted {
        handoff::recover(runtime_path, &identity, &workspaces).await?;
    }
    let plugins = crate::plugins::DaemonPlugins::start(
        runtime_path,
        state_path,
        &identity,
        metadata.clone(),
        Arc::clone(&workspaces),
    )
    .await;
    let mut auto_restore_task = (auto_restore != crate::AutoRestorePolicy::Off).then(|| {
        let workspaces = Arc::clone(&workspaces);
        let metadata = metadata.clone();
        crate::runtime::executor::spawn(async move {
            workspaces
                .auto_restore_on_startup(auto_restore, metadata)
                .await;
        })
    });
    let snapshot_loop = workspaces.spawn_cold_snapshot_loop();
    let upgrade_pipe = if autostarted {
        Some(Listener::bind(&runtime, DaemonPipe::Upgrade)?)
    } else {
        None
    };
    let mut controls = PeerTasks::new();
    let mut clients = PeerTasks::new();
    let mut preserving_terminals = false;
    corvid_async::pin!(shutdown);

    {
        let incoming_upgrade = upgrade::listen(upgrade_pipe.as_ref(), &identity);
        corvid_async::pin!(incoming_upgrade);
        // Keep each ConnectNamedPipe operation alive across unrelated events.
        let mut incoming_control = std::pin::pin!(control_pipe.accept());
        let mut incoming_client = std::pin::pin!(client_pipe.accept());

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
                        handoff::prepare(runtime_path, &identity, &workspaces, metadata.clone(), &mut clients, preserve).await
                    };
                    if request.respond(state_path, prepare).await.unwrap_or(false) {
                        preserving_terminals = preserve;
                        break;
                    }
                    let _ = handoff::cancel(runtime_path, &identity, &workspaces).await;
                    incoming_upgrade.set(upgrade::listen(upgrade_pipe.as_ref(), &identity));
                }
                peer = &mut incoming_control => {
                    incoming_control.set(control_pipe.accept());
                    let stream = match peer {
                        Ok(stream) => stream,
                        Err(error) => {
                            eprintln!("Corvid control pipe accept error: {error:#}");
                            continue;
                        }
                    };
                    if controls.len() < MAX_CONTROL_CONNECTIONS {
                        let identity = Arc::clone(&identity);
                        let metadata = metadata.clone();
                        let workspaces = Arc::clone(&workspaces);
                        controls.spawn(async move {
                            control::serve(stream, &identity, &metadata, &workspaces).await
                        });
                    }
                }
                peer = &mut incoming_client => {
                    incoming_client.set(client_pipe.accept());
                    let stream = match peer {
                        Ok(stream) => stream,
                        Err(error) => {
                            eprintln!("Corvid client pipe accept error: {error:#}");
                            continue;
                        }
                    };
                    if clients.len() < MAX_TUI_CONNECTIONS {
                        let identity = Arc::clone(&identity);
                        let workspaces = Arc::clone(&workspaces);
                        clients.spawn(async move {
                            tui::serve(stream, &identity, &workspaces).await
                        });
                    }
                }
            }
        }
    }
    drop(upgrade_pipe);
    drop(control_pipe);
    drop(client_pipe);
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
            .flush_cold_snapshots(crate::sync::cold_snapshots::SHUTDOWN_FLUSH_TIMEOUT)
            .await;
    }
    workspaces.shutdown().await?;
    drop(workspaces);
    crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, saver.finish())
        .await
        .context("metadata save shutdown timed out")??;
    Ok(())
}
