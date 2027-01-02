use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_extension_host::{
    ActionOrigin, BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL,
    ExtensionHostEvent, ExtensionHostMediator, ExtensionRegistry, ExtensionServer,
    ExtensionServerHandle, PluginKind, PluginPaneLaunchState, PluginPermission, PluginScope,
    PluginSupervisor, ReconcileMode, default_plugin_dirs, primary_user_plugins_dir,
    retire_and_shutdown, run_watch_reconcile_loop, store_fingerprint,
};
use corvid_hub::{HubHandle, HubServer, UnavailableActions, extract_host_snapshot_from_entities};
use corvid_protocol::wire::{
    ServiceResponse, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use crate::runtime::identity::Identity;
use crate::sync::metadata::MetadataView;
use crate::workspaces::Workspaces;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginCommand {
    pub(crate) plugin_id: String,
    pub(crate) plugin_name: String,
    pub(crate) action_id: String,
    pub(crate) title: String,
    pub(crate) can_launch: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct McpProviderEntry {
    pub(crate) plugin_id: String,
    pub(crate) service_id: String,
}

struct PendingWaiter {
    id: u64,
    tx: std::sync::mpsc::Sender<PluginPaneLaunchState>,
}

type LaunchWaiters = Mutex<HashMap<String, VecDeque<PendingWaiter>>>;

pub(crate) struct PluginBridgeInner {
    ext_handle: ExtensionServerHandle,
    spawn_tx: async_channel::Sender<String>,
    pending_launches: LaunchWaiters,
    next_waiter_id: AtomicU64,
}

#[derive(Clone, Default)]
pub(crate) struct PluginBridge {
    inner: Arc<Mutex<Option<Arc<PluginBridgeInner>>>>,
}

impl PluginBridge {
    pub(crate) fn attach(&self, inner: Arc<PluginBridgeInner>) {
        *self.inner.lock().unwrap() = Some(inner);
    }

    pub(crate) fn detach(&self) {
        if let Some(inner) = self.inner.lock().unwrap().take() {
            inner.pending_launches.lock().unwrap().clear();
        }
    }

    pub(crate) fn commands(&self) -> Vec<PluginCommand> {
        let Some(inner) = self.inner.lock().unwrap().clone() else {
            return Vec::new();
        };
        let registry = inner.ext_handle.registry_clone();
        let mut commands: Vec<_> = inner
            .ext_handle
            .command_entries()
            .into_iter()
            .filter_map(|cmd| {
                if registry
                    .authorize_action(&cmd.plugin_id, ActionOrigin::Command)
                    .is_err()
                {
                    return None;
                }
                let plugin = registry
                    .plugins()
                    .iter()
                    .find(|plugin| plugin.manifest.id == cmd.plugin_id)?;
                if plugin.manifest.kind.contains(&PluginKind::UiSurface) {
                    return None;
                }
                let runnable = plugin.has_runnable_entrypoint()
                    || inner.ext_handle.is_connected(&cmd.plugin_id);
                if !runnable {
                    return None;
                }
                let can_launch =
                    registry.has_permission(&cmd.plugin_id, PluginPermission::ActionLaunchPane);
                Some(PluginCommand {
                    plugin_id: cmd.plugin_id,
                    plugin_name: cmd.plugin_name,
                    action_id: cmd.action_id,
                    title: cmd.title,
                    can_launch,
                })
            })
            .collect();
        commands.sort_by(|a, b| {
            (&a.plugin_name, &a.title, &a.plugin_id, &a.action_id).cmp(&(
                &b.plugin_name,
                &b.title,
                &b.plugin_id,
                &b.action_id,
            ))
        });
        commands
    }

    pub(crate) fn invoke_command(
        &self,
        plugin_id: &str,
        action_id: &str,
        timeout: Duration,
    ) -> std::result::Result<Option<PluginPaneLaunchState>, String> {
        let Some(inner) = self.inner.lock().unwrap().clone() else {
            return Err("Plugin host is unavailable.".to_owned());
        };
        let registry = inner.ext_handle.registry_clone();
        registry
            .authorize_action(plugin_id, ActionOrigin::Command)
            .map_err(|err| err.to_string())?;
        let plugin = registry
            .plugins()
            .iter()
            .find(|plugin| plugin.manifest.id == plugin_id)
            .ok_or_else(|| format!("Plugin '{plugin_id}' is unavailable."))?;
        if plugin.manifest.kind.contains(&PluginKind::UiSurface) {
            return Err(format!(
                "Plugin '{plugin_id}' is a ui-surface plugin and cannot run in remote daemon scope."
            ));
        }
        let runnable = plugin.has_runnable_entrypoint() || inner.ext_handle.is_connected(plugin_id);
        if !runnable {
            return Err(format!("Plugin '{plugin_id}' executable is unavailable."));
        }
        if !registry.has_permission(plugin_id, PluginPermission::ActionLaunchPane) {
            match inner
                .ext_handle
                .invoke_or_queue_action(plugin_id, action_id.to_owned())
            {
                Ok(true) => return Ok(None),
                Ok(false) => {
                    let _ = inner.spawn_tx.try_send(plugin_id.to_owned());
                    return Ok(None);
                }
                Err(err) => return Err(format!("Could not invoke plugin '{plugin_id}': {err}")),
            }
        }

        let waiter_id = inner.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        inner
            .pending_launches
            .lock()
            .unwrap()
            .entry(plugin_id.to_owned())
            .or_default()
            .push_back(PendingWaiter { id: waiter_id, tx });

        match inner
            .ext_handle
            .invoke_or_queue_action(plugin_id, action_id.to_owned())
        {
            Ok(true) => {}
            Ok(false) => {
                let _ = inner.spawn_tx.try_send(plugin_id.to_owned());
            }
            Err(err) => {
                if let Some(queue) = inner.pending_launches.lock().unwrap().get_mut(plugin_id) {
                    queue.retain(|waiter| waiter.id != waiter_id);
                }
                return Err(format!("Could not invoke plugin '{plugin_id}': {err}"));
            }
        }

        let result = rx.recv_timeout(timeout).map_err(|err| match err {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                format!("Plugin '{plugin_id}' did not launch a pane in time.")
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                "Daemon is shutting down.".to_owned()
            }
        });
        if result.is_err()
            && let Some(queue) = inner.pending_launches.lock().unwrap().get_mut(plugin_id)
        {
            queue.retain(|waiter| waiter.id != waiter_id);
        }
        result.map(Some)
    }

    pub(crate) fn mcp_providers(&self) -> Vec<McpProviderEntry> {
        let Some(inner) = self.inner.lock().unwrap().clone() else {
            return Vec::new();
        };
        let registry = inner.ext_handle.registry_clone();
        let mut out = Vec::new();
        for plugin in registry.plugins() {
            if !registry.is_enabled(&plugin.manifest.id) {
                continue;
            }
            for service_id in &plugin.manifest.contributions.mcp_services {
                out.push(McpProviderEntry {
                    plugin_id: plugin.manifest.id.clone(),
                    service_id: service_id.clone(),
                });
            }
        }
        out
    }

    pub(crate) async fn call_service(
        &self,
        caller_plugin_id: &str,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> std::result::Result<ServiceResponse, ProtocolFault> {
        let ext_handle = {
            let guard = self.inner.lock().unwrap();
            let Some(inner) = guard.as_ref() else {
                return Err(ProtocolFault::new(
                    "ServiceUnavailable",
                    "plugin host is unavailable",
                ));
            };
            inner.ext_handle.clone()
        };
        ext_handle
            .call_service_from_host(caller_plugin_id, service_id, method, payload_json)
            .await
    }

    pub(crate) fn subscribe_service_stream(
        &self,
        service_id: &str,
        topics: Vec<String>,
    ) -> std::result::Result<corvid_extension_host::ServiceEventReceiver, ProtocolFault> {
        let ext_handle = {
            let guard = self.inner.lock().unwrap();
            let Some(inner) = guard.as_ref() else {
                return Err(ProtocolFault::new(
                    "ServiceUnavailable",
                    "plugin host is unavailable",
                ));
            };
            inner.ext_handle.clone()
        };
        ext_handle.subscribe_service_stream(service_id, topics)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn attach_ext_for_test(&self, ext_handle: ExtensionServerHandle) {
        let (spawn_tx, _spawn_rx) = async_channel::bounded(1);
        self.attach(Arc::new(PluginBridgeInner {
            ext_handle,
            spawn_tx,
            pending_launches: Mutex::new(HashMap::new()),
            next_waiter_id: AtomicU64::new(1),
        }));
    }
}

pub(crate) struct DaemonPlugins {
    stop_tx: async_channel::Sender<()>,
    hub_stop: async_channel::Sender<()>,
    ext_stop: async_channel::Sender<()>,
    bridge: PluginBridge,
    runtime_task: compio::runtime::JoinHandle<()>,
    hub_task: compio::runtime::JoinHandle<()>,
    ext_task: compio::runtime::JoinHandle<()>,
}

impl DaemonPlugins {
    pub(crate) async fn start(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
    ) -> Option<Self> {
        let current_exe = std::env::current_exe().ok();
        let (bundled_dirs, user_dirs) = default_plugin_dirs(current_exe.as_deref());
        let user_dir = primary_user_plugins_dir().ok();
        match Self::start_with_dirs_and_exe(
            runtime_path,
            state_path,
            identity,
            metadata,
            workspaces,
            bundled_dirs,
            user_dirs,
            user_dir,
            DEFAULT_RECONCILE_INTERVAL,
            current_exe,
        )
        .await
        {
            Ok(plugins) => Some(plugins),
            Err(error) => {
                eprintln!("corvidd: remote plugin runtime unavailable: {error:#}");
                None
            }
        }
    }

    #[cfg(all(test, unix))]
    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn start_with_dirs(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
        bundled_dirs: Vec<PathBuf>,
        user_dirs: Vec<PathBuf>,
        user_dir: Option<PathBuf>,
        reconcile_interval: Duration,
    ) -> Result<Self> {
        Self::start_with_dirs_and_exe(
            runtime_path,
            state_path,
            identity,
            metadata,
            workspaces,
            bundled_dirs,
            user_dirs,
            user_dir,
            reconcile_interval,
            None,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    async fn start_with_dirs_and_exe(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
        bundled_dirs: Vec<PathBuf>,
        user_dirs: Vec<PathBuf>,
        user_dir: Option<PathBuf>,
        reconcile_interval: Duration,
        current_exe: Option<PathBuf>,
    ) -> Result<Self> {
        let host_id = Uuid::parse_str(&identity.host_id).context("parsing daemon host_id")?;
        let epoch = Uuid::parse_str(&identity.epoch).context("parsing daemon epoch")?;

        let hub_runtime_dir = runtime_path.join("hub");
        let ext_runtime_dir = runtime_path.join("ext");

        let current_registry = if let Some(exe) = current_exe.as_deref() {
            ExtensionRegistry::discover_for_scope(Some(exe), PluginScope::Remote)
        } else {
            ExtensionRegistry::discover_in_dirs_for_scope(
                &bundled_dirs,
                &user_dirs,
                user_dir.as_deref(),
                PluginScope::Remote,
            )
        };

        let (hub_server, hub_handle) = HubServer::new(
            &hub_runtime_dir,
            host_id,
            epoch,
            Arc::new(UnavailableActions),
        )?;
        let storage_dir = state_path.join("plugin-storage");
        let (ext_server, ext_handle, ext_events) = ExtensionServer::new_with_storage_dir(
            &ext_runtime_dir,
            &storage_dir,
            current_registry.clone(),
            host_id,
            epoch,
        )?;
        ext_handle.set_mediator(Arc::new(DaemonMediator {
            host_id,
            epoch,
            metadata,
            workspaces: Arc::clone(&workspaces),
        }));
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));

        let (hub_stop, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_task = compio::runtime::spawn(async move {
            if let Err(error) = hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await {
                eprintln!("corvidd: Hub server stopped: {error:#}");
            }
        });

        let (ext_stop, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_task = compio::runtime::spawn(async move {
            if let Err(error) = ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await {
                eprintln!("corvidd: Extension server stopped: {error:#}");
            }
        });

        let ready_result = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, async {
            hub_ready_rx
                .recv()
                .await
                .context("waiting for daemon Hub server readiness")?;
            ext_ready_rx
                .recv()
                .await
                .context("waiting for daemon Extension server readiness")?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if let Err(error) = ready_result
            .map_err(anyhow::Error::from)
            .and_then(|res| res)
        {
            hub_stop.close();
            ext_stop.close();
            let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, hub_task).await;
            let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, ext_task).await;
            return Err(error);
        }

        let mut sequence_rx = workspaces.subscribe_sequence().await;
        publish_snapshot(&workspaces, &hub_handle, host_id, epoch).await;

        let (spawn_tx, spawn_rx) = async_channel::bounded::<String>(16);
        let bridge_inner = Arc::new(PluginBridgeInner {
            ext_handle: ext_handle.clone(),
            spawn_tx,
            pending_launches: Mutex::new(HashMap::new()),
            next_waiter_id: AtomicU64::new(1),
        });
        let bridge = workspaces.plugins().clone();
        bridge.attach(Arc::clone(&bridge_inner));

        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let ext_handle_sup = ext_handle.clone();
        let runtime_task = compio::runtime::spawn(async move {
            let mut sup = PluginSupervisor::with_scope(PluginScope::Remote);
            sup.set_extension_handle(ext_handle_sup);
            let supervisor = Arc::new(Mutex::new(sup));

            let init_supervisor = Arc::clone(&supervisor);
            let init_registry = current_registry;
            let init_ext_dir = ext_runtime_dir.clone();
            let init_bundled = bundled_dirs.clone();
            let init_user = user_dirs.clone();
            let init_state = user_dir.clone();
            let (init_errors, initial_fp) = crate::runtime::executor::blocking(move || {
                let errors = init_supervisor
                    .lock()
                    .unwrap()
                    .spawn_background_services(&init_registry, &init_ext_dir);
                let fp = store_fingerprint(&init_bundled, &init_user, init_state.as_deref());
                (errors, Some(fp))
            })
            .await
            .unwrap_or_else(|error| {
                eprintln!("corvidd: failed initial remote plugin scan: {error:#}");
                (Vec::new(), None)
            });
            for (plugin_id, error) in init_errors {
                eprintln!("corvidd: could not start remote plugin '{plugin_id}': {error:#}");
            }

            let (reconcile_stop_tx, reconcile_stop_rx) = async_channel::bounded::<()>(1);
            let reconcile_ext_dir = ext_runtime_dir.clone();
            let reconcile_task = compio::runtime::spawn(run_watch_reconcile_loop(
                reconcile_stop_rx,
                Arc::clone(&supervisor),
                ext_handle.clone(),
                reconcile_ext_dir,
                reconcile_interval,
                DEFAULT_GRACEFUL_STOP_TIMEOUT,
                ReconcileMode::WatchStore {
                    bundled_dirs,
                    user_dirs,
                    state_dir: user_dir,
                    scope: PluginScope::Remote,
                    current_exe,
                    on_registry_change: None,
                    initial_fingerprint: initial_fp,
                },
                BlockingRunner::Compio,
            ));

            loop {
                corvid_async::select! {
                    _ = stop_rx.recv() => break,
                    changed = sequence_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        publish_snapshot(&workspaces, &hub_handle, host_id, epoch).await;
                    }
                    req = spawn_rx.recv() => {
                        let Ok(plugin_id) = req else {
                            continue;
                        };
                        if !ext_handle.is_connected(&plugin_id)
                            && let Some(plugin) = ext_handle
                                .registry_clone()
                                .plugins()
                                .iter()
                                .find(|plugin| plugin.manifest.id == plugin_id)
                                .cloned()
                        {
                            let sup = Arc::clone(&supervisor);
                            let dir = ext_runtime_dir.clone();
                            compio::runtime::spawn(async move {
                                match crate::runtime::executor::blocking(move || {
                                    sup.lock().unwrap().spawn_plugin(&plugin, &dir)
                                })
                                .await
                                {
                                    Ok(Err(error)) | Err(error) => {
                                        eprintln!("corvidd: on-demand spawn for plugin '{plugin_id}' failed: {error:#}");
                                    }
                                    Ok(Ok(())) => {}
                                }
                            })
                            .detach();
                        }
                    }
                    event = ext_events.recv() => {
                        match event {
                            Ok(ExtensionHostEvent::SessionRestoreRequested(req)) => {
                                let workspaces = Arc::clone(&workspaces);
                                compio::runtime::spawn(async move {
                                    let request_id = format!("plugin-restore-{}", Uuid::new_v4());
                                    let restore = corvid_protocol::wire::RestoreWorkspace {
                                        workspace_id: req.workspace_id,
                                        pane_id: req.pane_id,
                                        mode: req.mode,
                                    };
                                    if let Err(error) = workspaces.restore_workspace(&restore, &request_id).await {
                                        eprintln!("corvidd: plugin '{}' session restore failed: {error:?}", req.plugin_id);
                                    }
                                })
                                .detach();
                            }
                            Ok(ExtensionHostEvent::PaneLaunchRequested(launch)) => {
                                if let Some(waiters) = bridge_inner
                                    .pending_launches
                                    .lock()
                                    .unwrap()
                                    .remove(&launch.plugin_id)
                                {
                                    for waiter in waiters {
                                        let _ = waiter.tx.send(launch.clone());
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
            bridge_inner.pending_launches.lock().unwrap().clear();
            drop(reconcile_stop_tx);
            let _ = reconcile_task.await;
            let _ = crate::runtime::executor::blocking(move || {
                retire_and_shutdown(&ext_handle, &supervisor, DEFAULT_GRACEFUL_STOP_TIMEOUT);
            })
            .await;
        });

        Ok(Self {
            stop_tx,
            hub_stop,
            ext_stop,
            bridge,
            runtime_task,
            hub_task,
            ext_task,
        })
    }

    pub(crate) async fn shutdown(self) {
        self.bridge.detach();
        self.stop_tx.close();
        // Keep the extension and hub servers alive while runtime_task runs
        // retire_and_shutdown so connected plugins receive RetirePlugin first.
        let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, self.runtime_task).await;
        self.hub_stop.close();
        self.ext_stop.close();
        let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, self.hub_task).await;
        let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, self.ext_task).await;
    }
}

async fn publish_snapshot(
    workspaces: &Workspaces,
    hub_handle: &HubHandle,
    host_id: Uuid,
    epoch: Uuid,
) {
    let Ok(capture) = workspaces.snapshot(false).await else {
        return;
    };
    let Ok(snapshot) = extract_host_snapshot_from_entities(
        host_id,
        epoch,
        capture.sequence,
        capture.entities.iter().map(|entity| entity.as_ref()),
    ) else {
        return;
    };
    hub_handle.upsert_host_snapshot(host_id, host_label(), snapshot);
}

fn host_label() -> String {
    #[cfg(windows)]
    let key = "COMPUTERNAME";
    #[cfg(not(windows))]
    let key = "HOSTNAME";

    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

struct DaemonMediator {
    host_id: Uuid,
    epoch: Uuid,
    metadata: MetadataView,
    workspaces: Arc<Workspaces>,
}

impl ExtensionHostMediator for DaemonMediator {
    fn register_pane_resume(
        &self,
        caller_plugin_id: &str,
        req: corvid_protocol::wire::RegisterPaneResume,
    ) -> Result<(), ProtocolFault> {
        if let Some(raw_host) = req.host_id.as_deref() {
            let requested = Uuid::parse_str(raw_host)
                .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
            if requested != self.host_id {
                return Err(ProtocolFault::new(
                    "HostMismatch",
                    &format!(
                        "target host '{requested}' does not match daemon host '{}'",
                        self.host_id
                    ),
                ));
            }
        }
        let epoch = Uuid::parse_str(&req.epoch)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid epoch"))?;
        if epoch != self.epoch {
            return Err(ProtocolFault::new(
                "EpochMismatch",
                "server epoch does not match live daemon",
            ));
        }
        let pane_id = Uuid::parse_str(&req.pane_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
        self.workspaces.register_plugin_resume_blocking(
            crate::workspaces::RegisterPluginResumeSpec {
                plugin_id: caller_plugin_id.to_owned(),
                pane_id,
                argv: req.argv,
                cwd: req.cwd,
                cwd_required: req.cwd_required,
                owner_pid: req.owner_pid,
            },
        )
    }

    fn clear_pane_resume(
        &self,
        caller_plugin_id: &str,
        req: corvid_protocol::wire::ClearPaneResume,
    ) -> Result<(), ProtocolFault> {
        if let Some(raw_host) = req.host_id.as_deref() {
            let requested = Uuid::parse_str(raw_host)
                .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
            if requested != self.host_id {
                return Err(ProtocolFault::new(
                    "HostMismatch",
                    &format!(
                        "target host '{requested}' does not match daemon host '{}'",
                        self.host_id
                    ),
                ));
            }
        }
        let epoch = Uuid::parse_str(&req.epoch)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid epoch"))?;
        if epoch != self.epoch {
            return Err(ProtocolFault::new(
                "EpochMismatch",
                "server epoch does not match live daemon",
            ));
        }
        let pane_id = Uuid::parse_str(&req.pane_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
        self.workspaces
            .clear_plugin_resume_blocking(crate::workspaces::ClearPluginResumeSpec {
                plugin_id: caller_plugin_id.to_owned(),
                pane_id,
            })
    }

    fn open_plugin_pane(
        &self,
        caller_plugin_id: &str,
        req: corvid_protocol::wire::OpenPluginPane,
    ) -> Result<corvid_protocol::wire::PluginPaneOpened, ProtocolFault> {
        if let Some(raw_host) = req.host_id.as_deref() {
            let requested = Uuid::parse_str(raw_host)
                .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
            if requested != self.host_id {
                return Err(ProtocolFault::new(
                    "HostMismatch",
                    &format!(
                        "target host '{requested}' does not match daemon host '{}'",
                        self.host_id
                    ),
                ));
            }
        }
        let workspace_raw = req
            .workspace_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ProtocolFault::new("InvalidArgument", "workspace_id is required"))?;
        let workspace_id = Uuid::parse_str(workspace_raw)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
        let source_pane_id = req
            .source_pane_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid source_pane_id"))?;
        let target = corvid_protocol::wire::PaneOpenTarget::try_from(req.target)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid target"))?;
        let loc =
            self.workspaces
                .open_plugin_pane_blocking(crate::workspaces::OpenPluginPaneSpec {
                    plugin_id: caller_plugin_id.to_owned(),
                    view_kind: req.view_kind,
                    title: req.title,
                    state_json: req.state_json,
                    workspace_id,
                    source_pane_id,
                    target,
                    split_axis: corvid_core::layout::Axis::Horizontal,
                })?;
        Ok(corvid_protocol::wire::PluginPaneOpened {
            pane_id: loc.pane.to_string(),
            tab_id: loc.tab.to_string(),
            workspace_id: loc.workspace.to_string(),
            host_id: self.host_id.to_string(),
        })
    }
    fn workspace_host(&self, workspace_id: &str) -> Option<Uuid> {
        crate::workspaces::io::resolve_workspace_root(&self.metadata, workspace_id)
            .ok()
            .map(|_| self.host_id)
    }

    fn workspace_read_file(
        &self,
        req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
        let (raw_root, canonical_root) =
            crate::workspaces::io::resolve_workspace_roots(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::read_workspace_file_in_roots(&raw_root, &canonical_root, &req)
    }

    fn workspace_list_dir(
        &self,
        req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::list_workspace_dir(&root, &req)
    }

    fn workspace_git_query(
        &self,
        req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::query_workspace_git(&root, &req)
    }

    fn workspace_scm_query(
        &self,
        req: corvid_protocol::wire::WorkspaceScmQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceScmQueryResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::query_workspace_scm(&root, &req)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use corvid_async::mpsc;
    use corvid_protocol::unix::RuntimeDir;

    use super::*;
    use crate::sync::metadata;
    use corvid_extension_host::PluginStoreState;

    #[compio::test]
    async fn daemon_plugins_runs_remote_only_publishes_hub_and_reconciles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        std::fs::create_dir_all(&runtime_path)?;
        std::fs::create_dir_all(&plugins_dir)?;

        let remote_marker = runtime_path
            .join("plugin-data")
            .join("community.remote-worker")
            .join("remote-marker.txt");
        let local_marker = runtime_path
            .join("plugin-data")
            .join("community.local-only")
            .join("local-marker.txt");

        let write_plugin = |folder: &str,
                            id: &str,
                            scope_json: &str,
                            marker_name: &str|
         -> Result<()> {
            let pdir = plugins_dir.join(folder);
            std::fs::create_dir_all(&pdir)?;
            let script = pdir.join("run.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$$\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"$CORVID_PLUGIN_DATA_DIR/{marker_name}\"\nsleep 30\n",
                ),
            )?;
            let mut perms = std::fs::metadata(&script)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms)?;
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{id}",
                        "version": "0.1.0",
                        "publisher": "community",
                        "trust": "user",
                        "kind": ["background-service"],
                        "scope": {scope_json},
                        "min_corvid_version": "0.14.0",
                        "entrypoint": {{ "unix": "run.sh" }},
                        "permissions": ["read.hosts", "read.terminals"]
                    }}"#
                ),
            )?;
            Ok(())
        };

        write_plugin(
            "remote-worker",
            "community.remote-worker",
            r#"["remote"]"#,
            "remote-marker.txt",
        )?;
        write_plugin(
            "local-only",
            "community.local-only",
            r#"["local"]"#,
            "local-marker.txt",
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir.clone()),
            Duration::from_millis(80),
        )
        .await?;

        let mut initial_pid = None;
        for _ in 0..50 {
            if let Ok(content) = std::fs::read_to_string(&remote_marker)
                && let Some((pid_str, rest)) = content.trim().split_once('|')
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                assert_eq!(rest, format!("{}|", runtime_path.join("ext").display()));
                initial_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let first_pid = initial_pid.expect("remote plugin should spawn");
        assert!(!local_marker.exists(), "local-only plugin must not spawn");

        let mut hub_client =
            corvid_hub::HubClient::connect(&runtime_path.join("hub"), "daemon-test").await?;
        let hosts = hub_client.list_hosts().await?;
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_id.to_string(), identity.host_id);
        drop(hub_client);

        let mut store_state = PluginStoreState::load(&plugins_dir)?;
        store_state.set_enabled("community.remote-worker", false);
        store_state.save(&plugins_dir)?;

        let mut stopped = false;
        for _ in 0..40 {
            let alive = unsafe { nix::libc::kill(first_pid, 0) } == 0;
            if !alive {
                stopped = true;
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(stopped, "disabled remote plugin should be stopped");

        let _ = std::fs::remove_file(&remote_marker);
        store_state.set_enabled("community.remote-worker", true);
        store_state.save(&plugins_dir)?;

        let mut second_pid = None;
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(&remote_marker)
                && let Some((pid_str, _)) = content.trim().split_once('|')
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                second_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(40)).await;
        }
        let restarted_pid = second_pid.expect("re-enabled remote plugin should spawn");
        assert_ne!(restarted_pid, first_pid);

        plugins.shutdown().await;
        let alive_after_shutdown = unsafe { nix::libc::kill(restarted_pid, 0) } == 0;
        assert!(
            !alive_after_shutdown,
            "shutdown should stop running remote plugin"
        );

        let _ = mpsc::channel::<()>(1);
        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn daemon_plugins_restarts_worker_when_binary_replaced_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("remote-worker");
        RuntimeDir::create_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let marker = runtime_path
            .join("plugin-data")
            .join("community.remote-worker")
            .join("build-marker.txt");
        let script = plugin_dir.join("run.sh");
        let write_script = |build_tag: &str| -> Result<()> {
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s|%s\\n' \"$$\" \"{build_tag}\" > \"{}\"\nsleep 30\n",
                    marker.display()
                ),
            )?;
            let mut perms = std::fs::metadata(&script)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms)?;
            Ok(())
        };

        write_script("build-1")?;
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.remote-worker",
                "name": "Remote Worker",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["read.terminals"]
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir.clone()),
            Duration::from_millis(80),
        )
        .await?;

        let mut first_pid = None;
        for _ in 0..50 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-1"
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                first_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let first_pid = first_pid.expect("initial build-1 worker should spawn");

        // Replace binary in-place at the same path and manifest version without restarting corvidd.
        write_script("build-2")?;

        let mut second_pid = None;
        for _ in 0..60 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-2"
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                second_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(30)).await;
        }
        let second_pid = second_pid.expect("reconcile loop should restart worker with build-2");
        assert_ne!(second_pid, first_pid);
        assert_ne!(
            unsafe { nix::libc::kill(first_pid, 0) },
            0,
            "previous build-1 worker should have been stopped"
        );

        plugins.shutdown().await;
        assert_ne!(
            unsafe { nix::libc::kill(second_pid, 0) },
            0,
            "shutdown should stop build-2 worker"
        );

        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn plugin_bridge_lists_dynamic_commands_and_launches_panes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("launcher-plugin");
        RuntimeDir::create_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let token_file = runtime_path
            .join("plugin-data")
            .join("community.launcher")
            .join("token");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${}\" > \"$CORVID_PLUGIN_DATA_DIR/token\"\nsleep 30\n",
                corvid_extension_host::ENV_PLUGIN_AUTH_TOKEN
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.launcher",
                "name": "Custom Launcher",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["ui.commands", "action.launch_pane"]
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir),
            Duration::from_millis(80),
        )
        .await?;

        let mut auth_token = None;
        for _ in 0..80 {
            if let Ok(token) = std::fs::read_to_string(&token_file)
                && !token.is_empty()
            {
                auth_token = Some(token);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let auth_token = auth_token.expect("background launcher plugin should write auth token");

        // Connect a test extension client representing community.launcher, register dynamic commands, and handle InvokePluginAction.
        use corvid_protocol::wire::envelope::Body;
        use corvid_protocol::wire::{
            LaunchPluginPane, PluginCommandContribution, PluginLaunchTarget as WireLaunchTarget,
            Pong, RegisterPlugin, RegisterPluginCommands,
        };
        use corvid_protocol::{
            CompioFrameReader, CompioFrameWriter, EXTENSION_HOST_CAPABILITY, FrameRole, PeerRole,
            check_hello_result, hello,
        };
        let ext_dir = runtime_path.join("ext");
        let (reg_tx, reg_rx) = corvid_async::oneshot::channel::<()>();
        let responder = compio::runtime::spawn(async move {
            let stream = corvid_extension_host::connect_extension(&ext_dir)
                .await
                .unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello-launcher-test".into(),
                Some("community.launcher".into()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().expect("hello reply");
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg-launcher".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: "community.launcher".into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: vec![
                            "ui.commands".into(),
                            "action.launch_pane".into(),
                        ],
                        auth_token: Some(auth_token),
                    }),
                ))
                .await
                .unwrap();
            assert!(matches!(
                reader.next_envelope().await.unwrap().and_then(|e| e.body),
                Some(Body::PluginRegistered(_))
            ));
            writer
                .envelope(&session.envelope(
                    Some("reg-cmds".into()),
                    Body::RegisterPluginCommands(RegisterPluginCommands {
                        plugin_id: "community.launcher".into(),
                        commands: vec![PluginCommandContribution {
                            id: "launch-custom".into(),
                            title: "Launch custom".into(),
                            action_id: Some("launch_custom".into()),
                        }],
                    }),
                ))
                .await
                .unwrap();
            assert!(matches!(
                reader.next_envelope().await.unwrap().and_then(|e| e.body),
                Some(Body::Pong(_))
            ));
            let _ = reg_tx.send(());

            while let Ok(Some(env)) = reader.next_envelope().await {
                match env.body {
                    Some(Body::InvokePluginAction(action)) => {
                        assert_eq!(action.action_id, "launch_custom");
                        writer
                            .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                            .await
                            .unwrap();
                        writer
                            .envelope(&session.envelope(
                                Some("launch-1".into()),
                                Body::LaunchPluginPane(LaunchPluginPane {
                                    plugin_id: "community.launcher".into(),
                                    label: "Custom Tool".into(),
                                    argv: vec!["custom-tool".into(), "--flag".into()],
                                    target: WireLaunchTarget::NewTab as i32,
                                    host_id: None,
                                    workspace_id: None,
                                }),
                            ))
                            .await
                            .unwrap();
                        loop {
                            match reader.next_envelope().await.ok().flatten() {
                                Some(reply) if matches!(reply.body, Some(Body::Pong(_))) => break,
                                Some(reply) if matches!(reply.body, Some(Body::Ping(_))) => {
                                    writer
                                        .envelope(
                                            &session
                                                .envelope(reply.request_id, Body::Pong(Pong {})),
                                        )
                                        .await
                                        .unwrap();
                                }
                                Some(_) => {}
                                None => panic!(
                                    "extension connection closed before LaunchPluginPane Pong"
                                ),
                            }
                        }
                        break;
                    }
                    Some(Body::Ping(_)) => {
                        writer
                            .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
        });
        reg_rx.await?;

        let commands = workspaces.plugins().commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].plugin_id, "community.launcher");
        assert_eq!(commands[0].action_id, "launch_custom");
        assert_eq!(commands[0].title, "Launch custom");
        assert!(commands[0].can_launch);

        let bridge = workspaces.plugins().clone();
        let launch = crate::runtime::executor::blocking(move || {
            bridge.invoke_command(
                "community.launcher",
                "launch_custom",
                Duration::from_secs(2),
            )
        })
        .await?
        .map_err(anyhow::Error::msg)?
        .expect("pane launch outcome");
        assert_eq!(launch.label, "Custom Tool");
        assert_eq!(
            launch.argv,
            vec!["custom-tool".to_owned(), "--flag".to_owned()]
        );
        assert_eq!(
            launch.target,
            corvid_extension_host::PluginLaunchTarget::NewTab
        );

        let _ = responder.await;
        plugins.shutdown().await;
        let _ = workspaces.plugins().invoke_command(
            "community.launcher",
            "launch_custom",
            Duration::from_millis(50),
        );

        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn bridge_lists_and_invokes_general_ui_commands_without_launch_pane() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("general-cmd");
        RuntimeDir::create_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let script = plugin_dir.join("run.sh");
        let token_file = runtime_path
            .join("plugin-data")
            .join("community.helper")
            .join("token");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${}\" > \"$CORVID_PLUGIN_DATA_DIR/token\"\nsleep 30\n",
                corvid_extension_host::ENV_PLUGIN_AUTH_TOKEN
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.helper",
                "name": "Helper",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["ui.commands"],
                "contributions": {
                    "commands": [
                        {
                            "id": "refresh",
                            "title": "Refresh cache",
                            "action": "refresh_cache"
                        }
                    ]
                }
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir),
            Duration::from_millis(80),
        )
        .await?;

        let commands = workspaces.plugins().commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].plugin_id, "community.helper");
        assert_eq!(commands[0].plugin_name, "Helper");
        assert_eq!(commands[0].action_id, "refresh_cache");
        assert_eq!(commands[0].title, "Refresh cache");
        assert!(!commands[0].can_launch);

        let mut auth_token = None;
        for _ in 0..80 {
            if let Ok(token) = std::fs::read_to_string(&token_file)
                && !token.is_empty()
            {
                auth_token = Some(token);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let auth_token = auth_token.expect("background helper plugin should write auth token");

        use corvid_protocol::wire::envelope::Body;
        use corvid_protocol::wire::{Pong, RegisterPlugin};
        use corvid_protocol::{
            CompioFrameReader, CompioFrameWriter, EXTENSION_HOST_CAPABILITY, FrameRole, PeerRole,
            check_hello_result, hello,
        };
        let ext_dir = runtime_path.join("ext");
        let (reg_tx, reg_rx) = corvid_async::oneshot::channel::<()>();
        let responder = compio::runtime::spawn(async move {
            let stream = corvid_extension_host::connect_extension(&ext_dir)
                .await
                .unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello-general-cmd".into(),
                Some("community.helper".into()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().expect("hello reply");
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg-helper".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: "community.helper".into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: vec!["ui.commands".into()],
                        auth_token: Some(auth_token),
                    }),
                ))
                .await
                .unwrap();
            assert!(matches!(
                reader.next_envelope().await.unwrap().and_then(|e| e.body),
                Some(Body::PluginRegistered(_))
            ));
            let _ = reg_tx.send(());

            while let Ok(Some(env)) = reader.next_envelope().await {
                match env.body {
                    Some(Body::InvokePluginAction(action)) => {
                        writer
                            .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                            .await
                            .unwrap();
                        return action.action_id;
                    }
                    Some(Body::Ping(_)) => {
                        writer
                            .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
            String::new()
        });
        reg_rx.await?;

        let bridge = workspaces.plugins().clone();
        let outcome = crate::runtime::executor::blocking(move || {
            bridge.invoke_command("community.helper", "refresh_cache", Duration::from_secs(2))
        })
        .await?
        .map_err(anyhow::Error::msg)?;
        assert!(outcome.is_none());
        assert_eq!(responder.await.unwrap(), "refresh_cache");

        plugins.shutdown().await;
        assert!(workspaces.plugins().commands().is_empty());
        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn control_endpoint_calls_remote_service_and_rejects_host_mismatch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("svc-provider");
        RuntimeDir::create_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let script = plugin_dir.join("run.sh");
        let token_file = runtime_path
            .join("plugin-data")
            .join("community.svc-provider")
            .join("token");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${}\" > \"$CORVID_PLUGIN_DATA_DIR/token\"\nsleep 30\n",
                corvid_extension_host::ENV_PLUGIN_AUTH_TOKEN
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.svc-provider",
                "name": "Service Provider",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "run.sh" },
                "provides": ["community.echo.v1"],
                "permissions": ["service.provide"]
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Arc::new(Identity::load(&state)?);
        let daemon_host_id = Uuid::parse_str(&identity.host_id)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata.clone(),
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir),
            Duration::from_millis(80),
        )
        .await?;

        let mut auth_token = None;
        for _ in 0..80 {
            if let Ok(token) = std::fs::read_to_string(&token_file)
                && !token.is_empty()
            {
                auth_token = Some(token);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let auth_token = auth_token.expect("provider plugin should write auth token");

        use corvid_protocol::wire::envelope::Body;
        use corvid_protocol::wire::{RegisterPlugin, RegisterService, ServiceResponse};
        use corvid_protocol::{
            CompioFrameReader, CompioFrameWriter, EXTENSION_HOST_CAPABILITY,
            EXTENSION_SERVICE_BUS_CAPABILITY, FrameRole, PeerRole, check_hello_result, hello,
        };
        let ext_dir = runtime_path.join("ext");
        let (ready_tx, ready_rx) = corvid_async::oneshot::channel::<()>();
        let provider_task = compio::runtime::spawn(async move {
            let stream = corvid_extension_host::connect_extension(&ext_dir)
                .await
                .unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello-provider".into(),
                Some("community.svc-provider".into()),
                vec![
                    EXTENSION_HOST_CAPABILITY.into(),
                    EXTENSION_SERVICE_BUS_CAPABILITY.into(),
                ],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().expect("hello reply");
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg-p".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: "community.svc-provider".into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: vec!["service.provide".into()],
                        auth_token: Some(auth_token),
                    }),
                ))
                .await
                .unwrap();
            assert!(matches!(
                reader.next_envelope().await.unwrap().and_then(|e| e.body),
                Some(Body::PluginRegistered(_))
            ));
            writer
                .envelope(&session.envelope(
                    Some("reg-s".into()),
                    Body::RegisterService(RegisterService {
                        plugin_id: "community.svc-provider".into(),
                        service_ids: vec!["community.echo.v1".into()],
                    }),
                ))
                .await
                .unwrap();
            assert!(matches!(
                reader.next_envelope().await.unwrap().and_then(|e| e.body),
                Some(Body::ServiceRegistered(_))
            ));
            let _ = ready_tx.send(());

            while let Ok(Some(env)) = reader.next_envelope().await {
                if let Some(Body::ServiceCallRequest(req)) = env.body {
                    writer
                        .envelope(&session.envelope(
                            None,
                            Body::ServiceResponse(ServiceResponse {
                                call_id: req.call_id,
                                ok: true,
                                payload_json: req.payload_json,
                                error_code: None,
                                error_message: None,
                            }),
                        ))
                        .await
                        .unwrap();
                    break;
                }
            }
        });
        ready_rx.await?;

        let (ctl_ready_tx, ctl_ready_rx) = corvid_async::oneshot::channel::<()>();
        let (ctl_stop_tx, ctl_stop_rx) = async_channel::bounded::<()>(1);
        let ctl_runtime_path = runtime_path.clone();
        let ctl_identity = Arc::clone(&identity);
        let ctl_metadata = metadata.clone();
        let ctl_workspaces = Arc::clone(&workspaces);
        let ctl_task = compio::runtime::spawn(async move {
            let runtime = RuntimeDir::create(&ctl_runtime_path).unwrap();
            let instance = runtime.lock_instance().unwrap();
            let control_socket = crate::runtime::platform::bind(
                &instance,
                corvid_protocol::unix::SocketRole::Control,
            )
            .await
            .unwrap();
            let _ = ctl_ready_tx.send(());
            loop {
                let accept = std::pin::pin!(control_socket.accept());
                let stop = std::pin::pin!(ctl_stop_rx.recv());
                match corvid_async::select! {
                    res = accept => res,
                    _ = stop => break,
                } {
                    Ok(Some(stream)) => {
                        let id = Arc::clone(&ctl_identity);
                        let md = ctl_metadata.clone();
                        let ws = Arc::clone(&ctl_workspaces);
                        compio::runtime::spawn(async move {
                            let _ = crate::server::control::serve(stream, &id, &md, &ws).await;
                        })
                        .detach();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });
        ctl_ready_rx.await?;

        let endpoint = corvid_client::ControlEndpoint::Local(runtime_path.clone());
        let mismatch = endpoint
            .call_remote_service(
                Some("corvid.desktop"),
                Some(Uuid::new_v4()),
                "community.echo.v1",
                "ping",
                b"{\"x\":1}".to_vec(),
            )
            .await
            .unwrap_err();
        let fault = mismatch
            .downcast_ref::<ProtocolFault>()
            .expect("expected ProtocolFault");
        assert_eq!(fault.code, "HostMismatch");

        let resp = endpoint
            .call_remote_service(
                Some("corvid.desktop"),
                Some(daemon_host_id),
                "community.echo.v1",
                "ping",
                b"{\"x\":1}".to_vec(),
            )
            .await?;
        assert!(resp.ok);
        assert_eq!(resp.payload_json, b"{\"x\":1}");

        provider_task.await.unwrap();
        ctl_stop_tx.close();
        let _ = ctl_task.await;
        plugins.shutdown().await;
        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn shutdown_delivers_retire_plugin_before_closing_extension_server() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("retire-test");
        RuntimeDir::create_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let script = plugin_dir.join("run.sh");
        let token_file = runtime_path
            .join("plugin-data")
            .join("community.retire-test")
            .join("token");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${}\" > \"$CORVID_PLUGIN_DATA_DIR/token\"\nsleep 30\n",
                corvid_extension_host::ENV_PLUGIN_AUTH_TOKEN
            ),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.retire-test",
                "name": "Retire Test",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["ui.commands"]
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Arc::new(Identity::load(&state)?);
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir),
            Duration::from_millis(80),
        )
        .await?;

        let mut auth_token = None;
        for _ in 0..80 {
            if let Ok(token) = std::fs::read_to_string(&token_file)
                && !token.is_empty()
            {
                auth_token = Some(token);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let auth_token = auth_token.expect("retire test plugin should write auth token");

        use corvid_protocol::wire::RegisterPlugin;
        use corvid_protocol::wire::envelope::Body;
        use corvid_protocol::{
            CompioFrameReader, CompioFrameWriter, EXTENSION_HOST_CAPABILITY, FrameRole, PeerRole,
            check_hello_result, hello,
        };
        let ext_dir = runtime_path.join("ext");
        let stream = corvid_extension_host::connect_extension(&ext_dir).await?;
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
        let greeting = hello(
            "hello-retire-test".into(),
            Some("community.retire-test".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await?;
        let reply = reader.next_envelope().await?.expect("hello reply");
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension)?;
        writer
            .envelope(&session.envelope(
                Some("reg-retire".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "community.retire-test".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec!["ui.commands".into()],
                    auth_token: Some(auth_token),
                }),
            ))
            .await?;
        assert!(matches!(
            reader.next_envelope().await?.and_then(|e| e.body),
            Some(Body::PluginRegistered(_))
        ));

        let shutdown_task = compio::runtime::spawn(async move {
            plugins.shutdown().await;
        });
        let saw_retire = crate::runtime::executor::time::timeout(Duration::from_secs(5), async {
            while let Ok(Some(env)) = reader.next_envelope().await {
                if matches!(env.body, Some(Body::RetirePlugin(_))) {
                    return true;
                }
            }
            false
        })
        .await?;
        assert!(
            saw_retire,
            "connected plugin should receive RetirePlugin before extension server closes"
        );
        drop(reader);
        let _ = writer;

        shutdown_task.await.unwrap();
        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }
}
