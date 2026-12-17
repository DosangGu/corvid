use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use corvid_async::mpsc;
use corvid_client::{ControlEndpoint, ControllerRequest, ControllerScope};
use corvid_extension_host::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL, DiscoveredPlugin,
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, ExtensionServerHandle,
    PluginSupervisor, ReconcileMode, reconcile_registry_update, run_reconcile_loop,
};
use corvid_hub::{HubActionHandler, HubAttentionKey, HubHandle, HubServer, HubTerminalTarget};
use gpui::{App, WindowId};
use uuid::Uuid;

use crate::terminal::session::Inventory;
use crate::windows::DesktopWindows;

pub(crate) struct PluginServices {
    pub(crate) hub_handle: HubHandle,
    pub(crate) hub_stop: Option<async_channel::Sender<()>>,
    pub(crate) hub_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) extension_handle: ExtensionServerHandle,
    pub(crate) extension_stop: Option<async_channel::Sender<()>>,
    pub(crate) extension_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) extension_runtime_dir: PathBuf,
    pub(crate) supervisor: std::sync::Arc<std::sync::Mutex<PluginSupervisor>>,
    pub(crate) supervisor_stop: Option<async_channel::Sender<()>>,
    pub(crate) ready: bool,
    pub(crate) pending_spawns: Vec<DiscoveredPlugin>,
    pub(crate) host_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, ControlEndpoint>>>,
    pub(crate) window_hosts: HashMap<WindowId, Uuid>,
    pub(crate) workspace_endpoints:
        std::sync::Arc<std::sync::Mutex<HashMap<Uuid, (Uuid, ControlEndpoint)>>>,
}

impl DesktopWindows {
    pub fn start_plugin_services(&self, cx: &mut App) -> Result<()> {
        if let Err(error) = self.start_plugin_services_inner(cx) {
            *self.0.plugin_error.borrow_mut() = Some(format!("{error:#}"));
            return Err(error);
        }
        Ok(())
    }

    fn start_plugin_services_inner(&self, cx: &mut App) -> Result<()> {
        if self.0.plugins.borrow().is_some() {
            return Ok(());
        }
        *self.0.plugin_error.borrow_mut() = None;
        let hub_runtime_dir = corvid_protocol::paths::desktop_hub_runtime(None)?.prepare()?;
        let ext_runtime_dir = corvid_protocol::paths::desktop_extension_runtime(None)?.prepare()?;

        let (focus_tx, mut focus_rx) = mpsc::channel::<(Uuid, Uuid, Uuid)>(8);
        let (ack_tx, mut ack_rx) = mpsc::channel::<HubAttentionKey>(16);
        let host_endpoints = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<
            Uuid,
            ControlEndpoint,
        >::new()));
        let actions = std::sync::Arc::new(DesktopHubActions {
            focus_tx,
            ack_tx,
            host_endpoints: std::sync::Arc::clone(&host_endpoints),
        });
        let hub_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (hub_server, hub_handle) =
            HubServer::new(&hub_runtime_dir, hub_id, epoch, actions.clone())?;
        let (hub_stop, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let (hub_err_tx, hub_err_rx) = async_channel::bounded::<String>(1);
        let hub_thread = corvid_async::task::worker("corvid-hub-server", move |runtime| {
            if let Err(error) = runtime.block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx))) {
                eprintln!("Corvid Hub server stopped: {error:#}");
                let _ = hub_err_tx.try_send(format!("{error:#}"));
            }
        })?;

        let registry = ExtensionRegistry::discover_default(std::env::current_exe().ok().as_deref());
        let mut supervisor =
            PluginSupervisor::with_scope(corvid_extension_host::PluginScope::Local);
        let storage_dir = self.0.state_dir.join("plugin-storage");
        let (ext_server, extension_handle, ext_events) = match ExtensionServer::new_with_storage_dir(
            &ext_runtime_dir,
            &storage_dir,
            registry.clone(),
            hub_id,
            epoch,
        ) {
            Ok(server) => server,
            Err(error) => {
                drop(hub_stop);
                let _ = std::thread::Builder::new()
                    .name("corvid-hub-cleanup".into())
                    .spawn(move || {
                        let _ = hub_thread.join();
                    });
                return Err(error);
            }
        };
        extension_handle.set_hub(hub_handle.clone(), actions);
        supervisor.set_extension_handle(extension_handle.clone());
        let workspace_endpoints = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<
            Uuid,
            (Uuid, ControlEndpoint),
        >::new()));
        extension_handle.set_mediator(std::sync::Arc::new(DesktopMediator {
            host_endpoints: std::sync::Arc::clone(&host_endpoints),
            workspace_endpoints: std::sync::Arc::clone(&workspace_endpoints),
        }));
        let (extension_stop, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let (ext_err_tx, ext_err_rx) = async_channel::bounded::<String>(1);
        let extension_thread =
            match corvid_async::task::worker("corvid-ext-server", move |runtime| {
                if let Err(error) =
                    runtime.block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
                {
                    eprintln!("Corvid Extension server stopped: {error:#}");
                    let _ = ext_err_tx.try_send(format!("{error:#}"));
                }
            }) {
                Ok(thread) => thread,
                Err(error) => {
                    drop(hub_stop);
                    drop(extension_stop);
                    let _ = std::thread::Builder::new()
                        .name("corvid-hub-cleanup".into())
                        .spawn(move || {
                            let _ = hub_thread.join();
                        });
                    return Err(error.into());
                }
            };

        let (supervisor_stop, supervisor_stop_rx) = async_channel::bounded::<()>(1);
        let supervisor_arc = std::sync::Arc::new(std::sync::Mutex::new(supervisor));
        *self
            .0
            .plugin_shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
            extension_handle.clone(),
            std::sync::Arc::clone(&supervisor_arc),
        ));
        *self.0.plugins.borrow_mut() = Some(PluginServices {
            hub_handle,
            hub_stop: Some(hub_stop),
            hub_thread: Some(hub_thread),
            extension_handle,
            extension_stop: Some(extension_stop),
            extension_thread: Some(extension_thread),
            extension_runtime_dir: ext_runtime_dir,
            supervisor: supervisor_arc,
            supervisor_stop: Some(supervisor_stop),
            ready: false,
            pending_spawns: Vec::new(),
            host_endpoints,
            window_hosts: HashMap::new(),
            workspace_endpoints,
        });

        let windows = self.clone();
        cx.spawn(async move |cx| {
            let (hub_res, ext_res) = corvid_async::join!(hub_ready_rx.recv(), ext_ready_rx.recv());
            let hub_ok = hub_res.is_ok();
            let ext_ok = ext_res.is_ok();
            if !hub_ok || !ext_ok {
                let mut reasons = Vec::new();
                if !hub_ok {
                    reasons.push(
                        hub_err_rx.recv().await.unwrap_or_else(|_| {
                            "Hub server exited before becoming ready".to_owned()
                        }),
                    );
                }
                if !ext_ok {
                    reasons.push(ext_err_rx.recv().await.unwrap_or_else(|_| {
                        "Extension server exited before becoming ready".to_owned()
                    }));
                }
                let reason = reasons.join("; ");
                cx.update(|cx| {
                    *windows.0.plugin_error.borrow_mut() = Some(reason.clone());
                    windows
                        .0
                        .plugin_shutdown
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    let failed = windows.0.plugins.borrow_mut().take();
                    let had_pending_spawns = if let Some(mut services) = failed {
                        let had_pending = !services.pending_spawns.is_empty();
                        services.supervisor_stop.take();
                        let hub_stop = services.hub_stop.take();
                        let ext_stop = services.extension_stop.take();
                        let hub_thread = services.hub_thread.take();
                        let ext_thread = services.extension_thread.take();
                        drop(hub_stop);
                        drop(ext_stop);
                        let _ = std::thread::Builder::new()
                            .name("corvid-plugin-cleanup".into())
                            .spawn(move || {
                                if let Some(handle) = hub_thread {
                                    let _ = handle.join();
                                }
                                if let Some(handle) = ext_thread {
                                    let _ = handle.join();
                                }
                            });
                        had_pending
                    } else {
                        false
                    };
                    if had_pending_spawns && !windows.0.quitting.get() {
                        windows.report_plugin_error(
                            format!("Desktop plugin services are unavailable: {reason}"),
                            cx,
                        );
                    }
                });
                return;
            }
            let bg_args = cx.update(|_| {
                let mut guard = windows.0.plugins.borrow_mut();
                let services = guard.as_mut()?;
                services.ready = true;
                *windows.0.plugin_error.borrow_mut() = None;
                let mut supervisor = services
                    .supervisor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (plugin_id, error) in
                    supervisor.spawn_background_services(&registry, &services.extension_runtime_dir)
                {
                    eprintln!("Could not start background plugin '{plugin_id}': {error:#}");
                }
                for plugin in services.pending_spawns.drain(..) {
                    if let Err(error) =
                        supervisor.spawn_plugin(&plugin, &services.extension_runtime_dir)
                    {
                        eprintln!("Could not start plugin '{}': {error:#}", plugin.manifest.id);
                    }
                }
                Some((
                    std::sync::Arc::clone(&services.supervisor),
                    services.extension_handle.clone(),
                    services.extension_runtime_dir.clone(),
                ))
            });
            let Some((supervisor, extension_handle, ext_dir)) = bg_args else {
                return;
            };
            let bg = cx.background_executor().clone();
            bg.spawn(run_reconcile_loop(
                supervisor_stop_rx,
                supervisor,
                extension_handle,
                ext_dir,
                DEFAULT_RECONCILE_INTERVAL,
                DEFAULT_GRACEFUL_STOP_TIMEOUT,
                ReconcileMode::RestartOnly,
                BlockingRunner::Inline,
            ))
            .await;
        })
        .detach();

        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Ok(event) = ext_events.recv().await {
                cx.update(|cx| windows.handle_extension_event(event, cx));
            }
        })
        .detach();

        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Some((host_id, remote_epoch, run_id)) = focus_rx.recv().await {
                cx.update(|cx| windows.route_plugin_focus(host_id, remote_epoch, run_id, None, cx));
            }
        })
        .detach();

        let ack_endpoints = {
            let guard = self.0.plugins.borrow();
            guard
                .as_ref()
                .map(|services| std::sync::Arc::clone(&services.host_endpoints))
        };
        if let Some(ack_endpoints) = ack_endpoints {
            const MAX_INFLIGHT_ACKS: usize = 4;
            let inflight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let bg = cx.background_executor().clone();
            bg.spawn(async move {
                while let Some(key) = ack_rx.recv().await {
                    let Ok(attention) = Uuid::parse_str(&key.attention_id) else {
                        continue;
                    };
                    let endpoint = ack_endpoints
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&key.host_id)
                        .cloned();
                    let Some(endpoint) = endpoint else {
                        continue;
                    };
                    if inflight
                        .try_update(
                            std::sync::atomic::Ordering::AcqRel,
                            std::sync::atomic::Ordering::Acquire,
                            |n| (n < MAX_INFLIGHT_ACKS).then_some(n + 1),
                        )
                        .is_err()
                    {
                        continue;
                    }
                    struct InflightGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);
                    impl Drop for InflightGuard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, std::sync::atomic::Ordering::Release);
                        }
                    }
                    let inflight_guard = InflightGuard(std::sync::Arc::clone(&inflight));
                    let terminal = key.terminal_id;
                    let scope = ControllerScope {
                        controller_id: Uuid::new_v4().to_string(),
                        host_id: key.host_id.to_string(),
                        server_epoch: key.epoch.to_string(),
                    };
                    if let Ok(runtime) = crate::terminal::session::session_runtime() {
                        runtime.spawn_local(move || async move {
                            let _guard = inflight_guard;
                            let _ = corvid_async::time::timeout(
                                corvid_protocol::COMMAND_TIMEOUT,
                                endpoint.controller(
                                    &scope,
                                    Uuid::new_v4().to_string(),
                                    ControllerRequest::Acknowledge {
                                        terminal,
                                        attention,
                                    },
                                ),
                            )
                            .await;
                        });
                    }
                }
            })
            .detach();
        }

        Ok(())
    }

    pub fn publish_hub_inventory(
        &self,
        window_id: WindowId,
        host_id: Uuid,
        _epoch: Uuid,
        label: String,
        endpoint: ControlEndpoint,
        inventory: &Inventory,
    ) {
        let mut guard = self.0.plugins.borrow_mut();
        let Some(services) = guard.as_mut() else {
            return;
        };
        let previous_host = services.window_hosts.insert(window_id, host_id);
        if let Some(old_host) = previous_host.filter(|&old| old != host_id)
            && !services.window_hosts.values().any(|&h| h == old_host)
        {
            prune_hub_host(services, old_host);
        }
        services
            .host_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(host_id, endpoint.clone());
        {
            let mut ws_map = services
                .workspace_endpoints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ws_map.retain(|_, (owner_host, _)| *owner_host != host_id);
            for ws in &inventory.workspaces {
                if let Ok(ws_id) = Uuid::parse_str(&ws.workspace_id) {
                    ws_map.insert(ws_id, (host_id, endpoint.clone()));
                }
            }
        }
        if let Some(snapshot) = inventory.hub_snapshot.clone() {
            services
                .hub_handle
                .upsert_host_snapshot(host_id, label, snapshot);
        }
    }

    pub fn clear_window_hub_host(&self, window_id: WindowId) {
        let mut guard = self.0.plugins.borrow_mut();
        let Some(services) = guard.as_mut() else {
            return;
        };
        if let Some(old_host) = services.window_hosts.remove(&window_id)
            && !services.window_hosts.values().any(|&h| h == old_host)
        {
            prune_hub_host(services, old_host);
        }
    }

    pub fn current_extensions(&self) -> ExtensionRegistry {
        if let Some(services) = self.0.plugins.borrow().as_ref() {
            return services.extension_handle.registry_clone();
        }
        ExtensionRegistry::discover_default(std::env::current_exe().ok().as_deref())
    }

    pub fn current_command_entries(&self) -> Vec<corvid_extension_host::CommandEntryState> {
        if let Some(services) = self.0.plugins.borrow().as_ref() {
            return services.extension_handle.command_entries();
        }
        self.current_extensions().command_entries().to_vec()
    }

    fn ensure_plugin_services_available(&self, cx: &mut App) -> Result<()> {
        if self.0.plugins.borrow().is_none() && !self.0.quitting.get() {
            self.start_plugin_services(cx)
                .context("Desktop plugin services are unavailable")?;
        }
        if self.0.plugins.borrow().is_none() {
            let reason = self.0.plugin_error.borrow().clone();
            match reason {
                Some(reason) => anyhow::bail!("Desktop plugin services are unavailable: {reason}"),
                None => anyhow::bail!("Desktop plugin services are unavailable"),
            }
        }
        Ok(())
    }

    fn dispatch_plugin_action(
        services: &mut PluginServices,
        plugin_id: &str,
        plugin: Option<&DiscoveredPlugin>,
        action_id: &str,
    ) -> Result<()> {
        let delivered = services
            .extension_handle
            .invoke_or_queue_action(plugin_id, action_id.to_owned())?;
        if !delivered && let Some(plugin) = plugin {
            if services.ready {
                services
                    .supervisor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .spawn_plugin(plugin, &services.extension_runtime_dir)?;
            } else if !services
                .pending_spawns
                .iter()
                .any(|queued| queued.manifest.id == plugin.manifest.id)
            {
                services.pending_spawns.push(plugin.clone());
            }
        }
        Ok(())
    }

    fn report_plugin_error(&self, message: String, cx: &mut App) {
        let target_id = self.0.last_action_window.get();
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        let target = target_id
            .and_then(|id| handles.iter().copied().find(|h| h.window_id() == id))
            .or_else(|| handles.into_iter().next());
        if let Some(handle) = target {
            let _ = handle.update(cx, |view, _, cx| {
                view.set_error(message, cx);
            });
        }
    }

    pub fn invoke_external_plugin_action(
        &self,
        window_id: WindowId,
        plugin: &DiscoveredPlugin,
        action_id: &str,
        cx: &mut App,
    ) -> Result<()> {
        self.0.last_action_window.set(Some(window_id));
        self.ensure_plugin_services_available(cx)?;
        let mut guard = self.0.plugins.borrow_mut();
        let services = guard
            .as_mut()
            .context("Desktop plugin services are unavailable")?;
        Self::dispatch_plugin_action(services, &plugin.manifest.id, Some(plugin), action_id)
    }

    pub(crate) fn invoke_plugin_action_by_id(
        &self,
        plugin_id: &str,
        action_id: &str,
        cx: &mut App,
    ) -> Result<()> {
        if let Some(origin) = self.fallback_workspace_origin() {
            self.0
                .last_action_window
                .set(Some(origin.window.window_id()));
        }
        self.ensure_plugin_services_available(cx)?;
        let registry = self.current_extensions();
        let plugin = registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id && registry.is_enabled(plugin_id))
            .cloned();
        let mut guard = self.0.plugins.borrow_mut();
        let services = guard
            .as_mut()
            .context("Desktop plugin services are unavailable")?;
        Self::dispatch_plugin_action(services, plugin_id, plugin.as_ref(), action_id)
    }

    pub fn reload_plugins_async(&self, cx: &mut App) -> gpui::Task<Result<ExtensionRegistry>> {
        if self.0.plugins.borrow().is_none() && !self.0.quitting.get() {
            let _ = self.start_plugin_services(cx);
        }
        let services = self.0.plugins.borrow().as_ref().map(|services| {
            (
                services.extension_handle.clone(),
                std::sync::Arc::clone(&services.supervisor),
                services.extension_runtime_dir.clone(),
            )
        });
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let exe = std::env::current_exe().ok();
            cx.background_executor()
                .spawn(async move {
                    let registry = ExtensionRegistry::discover_default(exe.as_deref());
                    if let Some((extension_handle, supervisor, ext_dir)) = services {
                        for (plugin_id, error) in reconcile_registry_update(
                            &extension_handle,
                            &supervisor,
                            registry,
                            &ext_dir,
                            DEFAULT_GRACEFUL_STOP_TIMEOUT,
                        ) {
                            eprintln!("Could not reconcile plugin '{plugin_id}': {error:#}");
                        }
                    }
                })
                .await;
            cx.update(|cx| {
                let live = windows.current_extensions();
                let commands = windows.current_command_entries();
                let handles: Vec<_> = windows
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
                    let registry = live.clone();
                    let commands = commands.clone();
                    let _ = handle.update(cx, |view, _, cx| {
                        view.apply_plugin_registry_reload(registry, commands, cx);
                    });
                }
                Ok(live)
            })
        })
    }

    fn handle_extension_event(&self, event: ExtensionHostEvent, cx: &mut App) {
        match event {
            ExtensionHostEvent::FocusRequested {
                host_id,
                remote_epoch,
                terminal_id: Some(terminal_id),
                peer_pid,
                ..
            } => {
                self.route_plugin_focus(host_id, remote_epoch, terminal_id, peer_pid, cx);
            }
            ExtensionHostEvent::CommandsUpdated { .. } => {
                let commands = self.current_command_entries();
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
                    let commands = commands.clone();
                    let _ = handle.update(cx, |view, _, cx| {
                        view.apply_plugin_commands_update(commands, cx);
                    });
                }
            }
            ExtensionHostEvent::PaneLaunchRequested(req) => {
                let target_id = self.0.last_action_window.get();
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                let targeted = req.host_id.is_some() || req.workspace_id.is_some();
                let matches = |handle: &gpui::WindowHandle<crate::workspace::WorkspaceView>| {
                    let host_id = req.host_id.as_deref();
                    let workspace_id = req.workspace_id.as_deref();
                    handle
                        .read_with(cx, |view, _| {
                            view.matches_plugin_target(host_id, workspace_id)
                        })
                        .unwrap_or(false)
                };
                let target = if targeted {
                    target_id
                        .and_then(|id| {
                            handles
                                .iter()
                                .copied()
                                .find(|h| h.window_id() == id && matches(h))
                        })
                        .or_else(|| handles.into_iter().find(|h| matches(h)))
                } else {
                    target_id
                        .and_then(|id| handles.iter().copied().find(|h| h.window_id() == id))
                        .or_else(|| handles.into_iter().next())
                };
                if let Some(handle) = target {
                    let _ = handle.update(cx, |view, window, cx| {
                        view.launch_plugin_pane(req, window, cx);
                    });
                }
            }
            ExtensionHostEvent::SessionRestoreRequested(req) => {
                let mode = corvid_protocol::wire::SessionRestoreMode::try_from(req.mode)
                    .unwrap_or(corvid_protocol::wire::SessionRestoreMode::Resume);
                let expected_host = req
                    .host_id
                    .as_deref()
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                let window_hosts = self
                    .0
                    .plugins
                    .borrow()
                    .as_ref()
                    .map(|services| services.window_hosts.clone())
                    .unwrap_or_default();
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
                    if let Some(expected) = expected_host
                        && window_hosts.get(&handle.window_id()).copied() != Some(expected)
                    {
                        continue;
                    }
                    let workspace_id = req.workspace_id.clone();
                    let pane_id = req.pane_id.clone();
                    let handled = handle
                        .update(cx, |view, window, cx| {
                            view.restore_agents_by_id(
                                &workspace_id,
                                pane_id.as_deref(),
                                Some(mode),
                                window,
                                cx,
                            )
                        })
                        .unwrap_or(false);
                    if handled {
                        break;
                    }
                }
            }
            ExtensionHostEvent::NotificationRequested(req) => {
                use crate::platform::notifications::ActivationTarget;

                let target = if let Some(focus) = req.focus_target
                    && let Some(terminal_id) = focus.terminal_id
                {
                    ActivationTarget::Terminal {
                        host_id: focus.host_id,
                        remote_epoch: focus.remote_epoch,
                        terminal_id,
                    }
                } else if let Some(action_id) = req.action_id {
                    ActivationTarget::PluginAction {
                        plugin_id: req.plugin_id.clone(),
                        action_id,
                    }
                } else if let Some(window_id) = self
                    .fallback_workspace_origin()
                    .and_then(|origin| self.window_entry_id(origin.window.window_id()))
                {
                    ActivationTarget::Window { window_id }
                } else {
                    ActivationTarget::OpenSettings
                };
                self.send_plugin_notification(
                    &req.plugin_id,
                    req.notification_id.as_deref(),
                    &req.title,
                    &req.body,
                    req.sound,
                    target,
                );
            }
            ExtensionHostEvent::NotificationDismissRequested(req) => {
                self.dismiss_plugin_notification(&req.plugin_id, &req.notification_id);
            }
            ExtensionHostEvent::FocusRequested { .. }
            | ExtensionHostEvent::PluginConnected { .. }
            | ExtensionHostEvent::PluginDisconnected { .. } => {}
        }
    }
}

struct DesktopHubActions {
    focus_tx: mpsc::Sender<(Uuid, Uuid, Uuid)>,
    ack_tx: mpsc::Sender<HubAttentionKey>,
    host_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, ControlEndpoint>>>,
}

impl HubActionHandler for DesktopHubActions {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
        self.focus_tx
            .try_send((target.host_id, target.epoch, target.terminal_id))
            .map_err(|_| ("Busy".to_owned(), "Desktop focus queue is full".to_owned()))
    }

    fn acknowledge_attention(
        &self,
        key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)> {
        if Uuid::parse_str(&key.attention_id).is_err() {
            return Err((
                "InvalidArgument".to_owned(),
                "Invalid attention ID".to_owned(),
            ));
        }
        let has_host = self
            .host_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&key.host_id);
        if !has_host {
            return Err((
                "HostNotFound".to_owned(),
                "Host is not connected".to_owned(),
            ));
        }
        self.ack_tx.try_send(key).map_err(|_| {
            (
                "Busy".to_owned(),
                "Desktop attention queue is full".to_owned(),
            )
        })
    }
}

fn prune_hub_host(services: &mut PluginServices, host_id: Uuid) {
    services.hub_handle.remove_host(host_id);
    services
        .host_endpoints
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&host_id);
    services
        .workspace_endpoints
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|_, (owner_host, _)| *owner_host != host_id);
}

struct DesktopMediator {
    host_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, ControlEndpoint>>>,
    workspace_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, (Uuid, ControlEndpoint)>>>,
}

impl DesktopMediator {
    fn parse_expected_host(
        host_id: Option<&str>,
    ) -> Result<Option<Uuid>, corvid_protocol::ProtocolFault> {
        host_id
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| corvid_protocol::ProtocolFault::new("InvalidArgument", "invalid host_id"))
    }

    fn endpoint_for_workspace(
        &self,
        workspace_id: &str,
        expected_host_id: Option<Uuid>,
    ) -> Result<ControlEndpoint, corvid_protocol::ProtocolFault> {
        let ws_uuid = Uuid::parse_str(workspace_id).map_err(|_| {
            corvid_protocol::ProtocolFault::new("InvalidArgument", "invalid workspace_id")
        })?;
        let (owner_host, endpoint) = self
            .workspace_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&ws_uuid)
            .cloned()
            .ok_or_else(|| {
                corvid_protocol::ProtocolFault::new("NotFound", "workspace host is not connected")
            })?;
        if let Some(expected) = expected_host_id
            && owner_host != expected
        {
            return Err(corvid_protocol::ProtocolFault::new(
                "HostMismatch",
                &format!(
                    "workspace '{workspace_id}' belongs to host '{owner_host}', not '{expected}'"
                ),
            ));
        }
        Ok(endpoint)
    }

    fn endpoint_for_host(
        &self,
        host_id: Uuid,
    ) -> Result<ControlEndpoint, corvid_protocol::ProtocolFault> {
        self.host_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&host_id)
            .cloned()
            .ok_or_else(|| corvid_protocol::ProtocolFault::new("NotFound", "host is not connected"))
    }

    fn map_err(err: anyhow::Error) -> corvid_protocol::ProtocolFault {
        if let Some(fault) = err.downcast_ref::<corvid_protocol::ProtocolFault>() {
            return fault.clone();
        }
        corvid_protocol::ProtocolFault::new(
            "Offline",
            &corvid_protocol::sanitize_fault_message(&format!("{err:#}")),
        )
    }

    fn run_on_endpoint<T, Fut>(
        &self,
        make_fut: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<T, corvid_protocol::ProtocolFault>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T>> + 'static,
    {
        let runtime = crate::terminal::session::session_runtime().map_err(|err| {
            corvid_protocol::ProtocolFault::new("Internal", &format!("runtime init failed: {err}"))
        })?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        runtime.spawn_local(move || async move {
            let _ = tx.send(make_fut().await);
        });
        rx.recv()
            .map_err(|_| {
                corvid_protocol::ProtocolFault::new(
                    "Internal",
                    "desktop runtime closed before reply",
                )
            })?
            .map_err(Self::map_err)
    }
}

impl corvid_extension_host::ExtensionHostMediator for DesktopMediator {
    fn workspace_host(&self, workspace_id: &str) -> Option<Uuid> {
        let ws_uuid = Uuid::parse_str(workspace_id).ok()?;
        self.workspace_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&ws_uuid)
            .map(|(owner_host, _)| *owner_host)
    }

    fn call_remote_service(
        &self,
        caller_plugin_id: &str,
        host_id: Uuid,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> Result<corvid_protocol::wire::ServiceResponse, corvid_protocol::ProtocolFault> {
        let endpoint = self.endpoint_for_host(host_id)?;
        let caller = caller_plugin_id.to_owned();
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        self.run_on_endpoint(move || async move {
            endpoint
                .call_remote_service(
                    Some(&caller),
                    Some(host_id),
                    &service_id,
                    &method,
                    payload_json,
                )
                .await
        })
    }

    fn workspace_read_file(
        &self,
        req: corvid_protocol::wire::WorkspaceReadFileRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceReadFileResponse, corvid_protocol::ProtocolFault>
    {
        let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
        let endpoint = self.endpoint_for_workspace(&req.workspace_id, expected_host)?;
        self.run_on_endpoint(move || async move { endpoint.workspace_read_file(req).await })
    }

    fn workspace_list_dir(
        &self,
        req: corvid_protocol::wire::WorkspaceListDirRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceListDirResponse, corvid_protocol::ProtocolFault>
    {
        let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
        let endpoint = self.endpoint_for_workspace(&req.workspace_id, expected_host)?;
        self.run_on_endpoint(move || async move { endpoint.workspace_list_dir(req).await })
    }

    fn workspace_git_query(
        &self,
        req: corvid_protocol::wire::WorkspaceGitQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceGitQueryResponse, corvid_protocol::ProtocolFault>
    {
        let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
        let endpoint = self.endpoint_for_workspace(&req.workspace_id, expected_host)?;
        self.run_on_endpoint(move || async move { endpoint.workspace_git_query(req).await })
    }

    fn scm_pr_query(
        &self,
        req: corvid_protocol::wire::ScmPrQueryRequest,
    ) -> Result<corvid_protocol::wire::ScmPrQueryResponse, corvid_protocol::ProtocolFault> {
        let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
        let endpoint = self.endpoint_for_workspace(&req.workspace_id, expected_host)?;
        self.run_on_endpoint(move || async move { endpoint.scm_pr_query(req).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_desktop_inventory_into_hub_snapshot() {
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let attention_id = Uuid::new_v4();

        let entities = vec![
            corvid_protocol::wire::SnapshotEntity {
                body: Some(corvid_protocol::wire::snapshot_entity::Body::Terminal(
                    corvid_protocol::wire::TerminalState {
                        terminal_id: terminal_id.to_string(),
                        location: Some(corvid_protocol::wire::ViewSelection {
                            workspace_id: workspace_id.to_string(),
                            tab_id: tab_id.to_string(),
                            pane_id: pane_id.to_string(),
                        }),
                        program_status: Some(corvid_protocol::wire::ProgramStatus {
                            phase: corvid_protocol::wire::ProgramPhase::Blocked as i32,
                            app: "aider".into(),
                            osc_7501: true,
                            ..Default::default()
                        }),
                        program_observed_unix_ms: Some(1_000),
                        ..Default::default()
                    },
                )),
            },
            corvid_protocol::wire::SnapshotEntity {
                body: Some(corvid_protocol::wire::snapshot_entity::Body::Attention(
                    corvid_protocol::wire::AttentionState {
                        terminal_id: terminal_id.to_string(),
                        attention_id: attention_id.to_string(),
                        reason: corvid_protocol::wire::AttentionReason::Input as i32,
                        created_unix_ms: 1_000,
                        acknowledged_unix_ms: None,
                    },
                )),
            },
        ];

        let snapshot =
            corvid_hub::extract_host_snapshot_from_entities(host_id, epoch, 0, &entities).unwrap();
        assert_eq!(snapshot.epoch, epoch);
        assert_eq!(snapshot.terminals.len(), 1);
        let terminal = snapshot.terminals.values().next().unwrap();
        assert_eq!(
            terminal
                .program_status
                .as_ref()
                .map(|status| status.app.as_str()),
            Some("aider")
        );
        assert_eq!(terminal.program_observed_unix_ms, Some(1_000));
        assert_eq!(snapshot.attention.len(), 1);
        let attention = snapshot.attention.values().next().unwrap();
        assert_eq!(attention.app_id.as_deref(), Some("aider"));
        assert!(!attention.acknowledged);
    }
}
