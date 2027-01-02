use std::path::PathBuf;

use anyhow::{Context, Result};
use corvid_async::mpsc;
use corvid_extension_host::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL, DiscoveredPlugin,
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, ExtensionServerHandle, PluginKind,
    PluginPermission, PluginScope, PluginSupervisor, ReconcileMode, reconcile_registry_update,
    run_reconcile_loop,
};
use corvid_hub::{HubActionHandler, HubHandle, HubServer, HubTerminalTarget};
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{OpenPluginPane, PluginPaneOpened};
use gpui::{App, WeakEntity, WindowId};
use uuid::Uuid;

use crate::host_registry::HostRouter;
use crate::windows::DesktopWindows;
use crate::workspace::plugin_pane::PluginPaneView;

struct OpenPluginPaneRequest {
    plugin_id: String,
    req: OpenPluginPane,
    reply: std::sync::mpsc::SyncSender<Result<PluginPaneOpened, ProtocolFault>>,
}

#[derive(Clone)]
pub(crate) struct PluginSnapshot {
    pub(crate) registry: std::rc::Rc<ExtensionRegistry>,
    pub(crate) commands: std::rc::Rc<Vec<corvid_extension_host::CommandEntryState>>,
}

pub(crate) struct PluginServices {
    pub(crate) hub_handle: HubHandle,
    pub(crate) hub_stop: Option<async_channel::Sender<()>>,
    pub(crate) hub_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) extension_handle: ExtensionServerHandle,
    pub(crate) extension_stop: Option<async_channel::Sender<()>>,
    pub(crate) extension_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) extension_runtime_dir: PathBuf,
    pub(crate) remote_service_events: crate::remote_service_events::RemoteServiceEventHub,
    pub(crate) supervisor: std::sync::Arc<std::sync::Mutex<PluginSupervisor>>,
    pub(crate) supervisor_stop: Option<async_channel::Sender<()>>,
    pub(crate) ready: bool,
    pub(crate) pending_spawns: Vec<DiscoveredPlugin>,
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
        let (focus_pane_tx, mut focus_pane_rx) = mpsc::channel::<PluginPaneOpened>(8);
        let (open_pane_tx, mut open_pane_rx) = mpsc::channel::<OpenPluginPaneRequest>(8);
        let host_router = self.0.host_router.clone();
        let actions = std::sync::Arc::new(DesktopHubActions { focus_tx });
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
        hub_handle.set_service_bridge(std::sync::Arc::new(DesktopHubServiceBridge {
            extension_handle: extension_handle.clone(),
        }));
        supervisor.set_extension_handle(extension_handle.clone());
        let remote_service_events = crate::remote_service_events::RemoteServiceEventHub::new(
            host_router.clone(),
            extension_handle.clone(),
        );
        extension_handle.set_mediator(std::sync::Arc::new(DesktopMediator {
            host_router: host_router.clone(),
            remote_service_events: remote_service_events.clone(),
            open_pane_tx,
            focus_pane_tx,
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
            remote_service_events,
            supervisor: supervisor_arc,
            supervisor_stop: Some(supervisor_stop),
            ready: false,
            pending_spawns: Vec::new(),
        });
        self.set_plugin_snapshot(registry.clone(), registry.command_entries().to_vec());
        self.notify_workspace_views(cx);
        self.hydrate_hub_from_host_registry();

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
                    windows.reset_plugin_commands_to_static();
                    windows.notify_workspace_views(cx);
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

        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Some(request) = open_pane_rx.recv().await {
                cx.update(|cx| windows.handle_open_plugin_pane(request, cx));
            }
        })
        .detach();

        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Some(opened) = focus_pane_rx.recv().await {
                cx.update(|cx| windows.focus_opened_plugin_pane(opened, cx));
            }
        })
        .detach();

        Ok(())
    }

    pub(crate) fn plugin_snapshot(&self) -> PluginSnapshot {
        if let Some(snapshot) = self.0.plugin_snapshot.borrow().as_ref() {
            return snapshot.clone();
        }
        let (registry, commands) = {
            let guard = self.0.plugins.borrow();
            if let Some(services) = guard.as_ref() {
                (
                    services.extension_handle.registry_clone(),
                    services.extension_handle.command_entries(),
                )
            } else {
                let registry =
                    ExtensionRegistry::discover_default(std::env::current_exe().ok().as_deref());
                let commands = registry.command_entries().to_vec();
                (registry, commands)
            }
        };
        self.set_plugin_snapshot(registry, commands)
    }

    fn set_plugin_snapshot(
        &self,
        registry: ExtensionRegistry,
        commands: Vec<corvid_extension_host::CommandEntryState>,
    ) -> PluginSnapshot {
        let snapshot = PluginSnapshot {
            registry: std::rc::Rc::new(registry),
            commands: std::rc::Rc::new(commands),
        };
        *self.0.plugin_snapshot.borrow_mut() = Some(snapshot.clone());
        snapshot
    }

    fn update_plugin_commands(&self, commands: Vec<corvid_extension_host::CommandEntryState>) {
        let existing_registry = self
            .0
            .plugin_snapshot
            .borrow()
            .as_ref()
            .map(|snapshot| std::rc::Rc::clone(&snapshot.registry));
        let registry = existing_registry.unwrap_or_else(|| {
            let guard = self.0.plugins.borrow();
            if let Some(services) = guard.as_ref() {
                std::rc::Rc::new(services.extension_handle.registry_clone())
            } else {
                std::rc::Rc::new(ExtensionRegistry::discover_default(
                    std::env::current_exe().ok().as_deref(),
                ))
            }
        });
        *self.0.plugin_snapshot.borrow_mut() = Some(PluginSnapshot {
            registry,
            commands: std::rc::Rc::new(commands),
        });
    }

    fn reset_plugin_commands_to_static(&self) {
        let next = self.0.plugin_snapshot.borrow().as_ref().map(|existing| {
            let commands = existing.registry.command_entries().to_vec();
            PluginSnapshot {
                registry: std::rc::Rc::clone(&existing.registry),
                commands: std::rc::Rc::new(commands),
            }
        });
        if let Some(snapshot) = next {
            *self.0.plugin_snapshot.borrow_mut() = Some(snapshot);
        }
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
        let registry = self.plugin_snapshot().registry;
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

    pub(crate) fn extension_handle(&self) -> Option<ExtensionServerHandle> {
        self.0
            .plugins
            .borrow()
            .as_ref()
            .map(|services| services.extension_handle.clone())
    }

    pub(crate) fn register_plugin_pane_view(
        &self,
        instance_id: Uuid,
        view: WeakEntity<PluginPaneView>,
    ) {
        self.0
            .plugin_pane_views
            .borrow_mut()
            .insert(instance_id, view);
    }

    pub(crate) fn unregister_plugin_pane_view(&self, instance_id: Uuid) {
        self.0.plugin_pane_views.borrow_mut().remove(&instance_id);
    }

    pub(crate) fn ensure_pane_plugin_running(&self, plugin_id: &str, cx: &mut App) -> Result<()> {
        self.ensure_plugin_services_available(cx)?;
        let registry = self.plugin_snapshot().registry;
        anyhow::ensure!(
            registry.is_enabled(plugin_id),
            "plugin '{plugin_id}' is disabled"
        );
        let plugin = registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .with_context(|| format!("unknown plugin '{plugin_id}'"))?
            .clone();
        anyhow::ensure!(
            plugin.manifest.supports_scope(PluginScope::Local),
            "plugin '{plugin_id}' does not support Desktop local scope"
        );
        anyhow::ensure!(
            plugin.manifest.kind.contains(&PluginKind::Pane),
            "plugin '{plugin_id}' does not declare kind 'pane'"
        );
        anyhow::ensure!(
            plugin
                .manifest
                .permissions
                .contains(&PluginPermission::UiPane),
            "plugin '{plugin_id}' lacks 'ui.pane' permission"
        );
        let mut guard = self.0.plugins.borrow_mut();
        let services = guard
            .as_mut()
            .context("Desktop plugin services are unavailable")?;
        if services.ready {
            services
                .supervisor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ensure_pane_plugin_running(
                    &registry,
                    plugin_id,
                    &services.extension_runtime_dir,
                )?;
        } else if !services
            .pending_spawns
            .iter()
            .any(|queued| queued.manifest.id == plugin.manifest.id)
        {
            services.pending_spawns.push(plugin);
        }
        Ok(())
    }

    fn focus_opened_plugin_pane(&self, opened: PluginPaneOpened, cx: &mut App) {
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        let target = handles.into_iter().find(|handle| {
            handle
                .read_with(cx, |view, _| {
                    view.matches_plugin_target(Some(&opened.host_id), Some(&opened.workspace_id))
                })
                .unwrap_or(false)
        });
        if let Some(handle) = target {
            let selection = corvid_protocol::wire::ViewSelection {
                workspace_id: opened.workspace_id,
                tab_id: opened.tab_id,
                pane_id: opened.pane_id,
            };
            let _ = handle.update(cx, |view, window, cx| {
                view.focus_plugin_pane_selection(selection, window, cx);
            });
        }
    }

    fn handle_open_plugin_pane(&self, request: OpenPluginPaneRequest, cx: &mut App) {
        let OpenPluginPaneRequest {
            plugin_id,
            req,
            reply,
        } = request;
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
        let Some(handle) = target else {
            let _ = reply.send(Err(ProtocolFault::new(
                "NotFound",
                "no matching Desktop workspace window is open",
            )));
            return;
        };
        if let Err(error) = handle.update(cx, |view, window, cx| {
            view.open_plugin_pane_from_plugin(plugin_id, req, reply.clone(), window, cx);
        }) {
            let _ = reply.send(Err(ProtocolFault::new(
                "Offline",
                &corvid_protocol::sanitize_fault_message(&format!("{error:#}")),
            )));
        }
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
            let fallback_registry = cx
                .background_executor()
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
                        None
                    } else {
                        Some(registry)
                    }
                })
                .await;
            cx.update(|cx| {
                let (live, commands) = {
                    let guard = windows.0.plugins.borrow();
                    if let Some(services) = guard.as_ref() {
                        (
                            services.extension_handle.registry_clone(),
                            services.extension_handle.command_entries(),
                        )
                    } else {
                        let live = fallback_registry.unwrap_or_else(|| {
                            ExtensionRegistry::discover_default(
                                std::env::current_exe().ok().as_deref(),
                            )
                        });
                        let commands = live.command_entries().to_vec();
                        (live, commands)
                    }
                };
                windows.set_plugin_snapshot(live.clone(), commands);
                windows.notify_workspace_views(cx);
                if let Some(handle) = *windows.0.plugins_window.borrow() {
                    let _ = handle.update(cx, |_, _, cx| cx.notify());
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
                let commands = self
                    .0
                    .plugins
                    .borrow()
                    .as_ref()
                    .map(|services| services.extension_handle.command_entries());
                if let Some(commands) = commands {
                    self.update_plugin_commands(commands);
                    self.notify_workspace_views(cx);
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
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                let mut handled = false;
                for handle in handles {
                    let expected_host_str = req.host_id.clone();
                    let workspace_id = req.workspace_id.clone();
                    let pane_id = req.pane_id.clone();
                    handled = handle
                        .update(cx, |view, window, cx| {
                            if expected_host.is_some()
                                && !view.matches_plugin_target(expected_host_str.as_deref(), None)
                            {
                                return false;
                            }
                            view.restore_sessions_by_id(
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
                if !handled {
                    self.route_background_session_restore(
                        expected_host,
                        &req.workspace_id,
                        req.pane_id.as_deref(),
                        mode,
                        cx,
                    );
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
                    cx,
                );
            }
            ExtensionHostEvent::NotificationDismissRequested(req) => {
                self.dismiss_plugin_notification(&req.plugin_id, &req.notification_id);
            }
            ExtensionHostEvent::PaneSurfaceAttached {
                instance_id,
                generation,
                ..
            } => {
                let entity = self
                    .0
                    .plugin_pane_views
                    .borrow()
                    .get(&instance_id)
                    .and_then(WeakEntity::upgrade);
                if let Some(entity) = entity {
                    entity.update(cx, |view, _| view.on_surface_attached(generation));
                }
            }
            ExtensionHostEvent::PaneFramePresented { frame, .. } => {
                if let Ok(instance_id) = Uuid::parse_str(&frame.instance_id) {
                    let entity = self
                        .0
                        .plugin_pane_views
                        .borrow()
                        .get(&instance_id)
                        .and_then(WeakEntity::upgrade);
                    if let Some(entity) = entity {
                        entity.update(cx, |view, cx| view.on_frame_presented(frame, cx));
                    }
                }
            }
            ExtensionHostEvent::PaneUiTreePresented { .. } => {}
            ExtensionHostEvent::PaneHostActionRequested { request, .. } => {
                if let Ok(instance_id) = Uuid::parse_str(&request.instance_id) {
                    let entity = self
                        .0
                        .plugin_pane_views
                        .borrow()
                        .get(&instance_id)
                        .and_then(WeakEntity::upgrade);
                    if let Some(entity) = entity {
                        let handles: Vec<_> = self
                            .0
                            .entries
                            .borrow()
                            .values()
                            .map(|entry| entry.handle)
                            .collect();
                        let owning = handles.into_iter().find(|handle| {
                            handle
                                .read_with(cx, |ws, cx| ws.owns_plugin_pane(instance_id, cx))
                                .unwrap_or(false)
                        });
                        if let Some(handle) = owning {
                            let _ = handle.update(cx, |_, window, cx| {
                                entity.update(cx, |view, cx| {
                                    view.on_host_action(request, Some(window), cx);
                                });
                            });
                        } else {
                            entity.update(cx, |view, cx| view.on_host_action(request, None, cx));
                        }
                    }
                }
            }
            ExtensionHostEvent::PluginConnected { plugin_id, .. } => {
                let views: Vec<_> = self
                    .0
                    .plugin_pane_views
                    .borrow()
                    .values()
                    .filter_map(WeakEntity::upgrade)
                    .filter(|entity| entity.read(cx).plugin_id() == plugin_id)
                    .collect();
                for entity in views {
                    entity.update(cx, |view, cx| view.on_plugin_connected(cx));
                }
            }
            ExtensionHostEvent::PluginDisconnected { plugin_id } => {
                let views: Vec<_> = self
                    .0
                    .plugin_pane_views
                    .borrow()
                    .values()
                    .filter_map(WeakEntity::upgrade)
                    .filter(|entity| entity.read(cx).plugin_id() == plugin_id)
                    .collect();
                for entity in views {
                    entity.update(cx, |view, cx| view.on_plugin_disconnected(cx));
                }
            }
            ExtensionHostEvent::FocusRequested { .. } => {}
        }
    }
}

struct DesktopHubActions {
    focus_tx: mpsc::Sender<(Uuid, Uuid, Uuid)>,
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
}

const HUB_ALLOWED_AI_AGENTS_SERVICE: &str = "ai.agents.v1";
const HUB_ALLOWED_AI_AGENTS_METHODS: &[&str] = &[
    "get_snapshot",
    "list_providers",
    "list_launchable_providers",
    "resolve_provider",
    "pin_agent",
    "unpin_agent",
    "acknowledge_attention",
    "score_runs",
];
const HUB_ALLOWED_AI_AGENTS_TOPICS: &[&str] = &["agents.updated"];
const HUB_EXTERNAL_CALLER_ID: &str = "corvid.hub-external";

fn validate_hub_service_call(
    service_id: &str,
    method: &str,
) -> std::result::Result<(), corvid_protocol::ProtocolFault> {
    if service_id != HUB_ALLOWED_AI_AGENTS_SERVICE {
        return Err(corvid_protocol::ProtocolFault::new(
            "PermissionDenied",
            &format!("service '{service_id}' is not exposed through the Hub bridge"),
        ));
    }
    if !HUB_ALLOWED_AI_AGENTS_METHODS.contains(&method) {
        return Err(corvid_protocol::ProtocolFault::new(
            "PermissionDenied",
            &format!("method '{method}' on '{service_id}' is not exposed through the Hub bridge"),
        ));
    }
    Ok(())
}

fn normalize_hub_service_topics(
    service_id: &str,
    topics: Vec<String>,
) -> std::result::Result<Vec<String>, corvid_protocol::ProtocolFault> {
    if service_id != HUB_ALLOWED_AI_AGENTS_SERVICE {
        return Err(corvid_protocol::ProtocolFault::new(
            "PermissionDenied",
            &format!("service '{service_id}' is not exposed through the Hub bridge"),
        ));
    }
    if topics.is_empty() {
        return Ok(HUB_ALLOWED_AI_AGENTS_TOPICS
            .iter()
            .map(|topic| (*topic).to_owned())
            .collect());
    }
    for topic in &topics {
        if !HUB_ALLOWED_AI_AGENTS_TOPICS.contains(&topic.as_str()) {
            return Err(corvid_protocol::ProtocolFault::new(
                "PermissionDenied",
                &format!("topic '{topic}' on '{service_id}' is not exposed through the Hub bridge"),
            ));
        }
    }
    Ok(topics)
}

struct ExtensionServiceStream(corvid_extension_host::ServiceEventReceiver);

impl corvid_hub::HubServiceStream for ExtensionServiceStream {
    fn recv(&mut self) -> corvid_hub::HubServiceRecvFuture<'_> {
        Box::pin(async move {
            match self.0.recv().await? {
                corvid_extension_host::ServiceStreamItem::Events(batch) => {
                    Some(corvid_hub::HubServiceEvent::Events(batch))
                }
                corvid_extension_host::ServiceStreamItem::ProviderChanged(changed) => {
                    Some(corvid_hub::HubServiceEvent::ProviderChanged(changed))
                }
            }
        })
    }
}

struct DesktopHubServiceBridge {
    extension_handle: ExtensionServerHandle,
}

impl corvid_hub::HubServiceBridge for DesktopHubServiceBridge {
    fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> corvid_hub::HubServiceFuture {
        if let Err(fault) = validate_hub_service_call(service_id, method) {
            return Box::pin(async move { Err(fault) });
        }
        let handle = self.extension_handle.clone();
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            handle
                .call_service_from_host(HUB_EXTERNAL_CALLER_ID, &service_id, &method, payload_json)
                .await
        })
    }

    fn subscribe_service(
        &self,
        service_id: &str,
        topics: Vec<String>,
    ) -> std::result::Result<Box<dyn corvid_hub::HubServiceStream>, corvid_protocol::ProtocolFault>
    {
        let normalized = normalize_hub_service_topics(service_id, topics)?;
        let rx = self
            .extension_handle
            .subscribe_service_stream(service_id, normalized)?;
        Ok(Box::new(ExtensionServiceStream(rx)))
    }
}

struct DesktopMediator {
    host_router: HostRouter,
    remote_service_events: crate::remote_service_events::RemoteServiceEventHub,
    open_pane_tx: mpsc::Sender<OpenPluginPaneRequest>,
    focus_pane_tx: mpsc::Sender<PluginPaneOpened>,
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
    ) -> Result<corvid_client::ControlEndpoint, corvid_protocol::ProtocolFault> {
        let ws_uuid = Uuid::parse_str(workspace_id).map_err(|_| {
            corvid_protocol::ProtocolFault::new("InvalidArgument", "invalid workspace_id")
        })?;
        self.host_router
            .endpoint_for_workspace_with_host(ws_uuid, expected_host_id)
    }

    fn endpoint_for_host(
        &self,
        host_id: Uuid,
    ) -> Result<corvid_client::ControlEndpoint, corvid_protocol::ProtocolFault> {
        self.host_router
            .endpoint_for_host(host_id)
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
        self.host_router.host_for_workspace(ws_uuid)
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

    fn subscribe_remote_service(
        &self,
        _caller_plugin_id: &str,
        host_id: Uuid,
        service_id: &str,
        topics: Vec<String>,
    ) -> Result<(), corvid_protocol::ProtocolFault> {
        self.remote_service_events
            .subscribe(host_id, service_id, topics)
    }

    fn unsubscribe_remote_service(
        &self,
        _caller_plugin_id: &str,
        host_id: Uuid,
        service_id: &str,
    ) -> Result<(), corvid_protocol::ProtocolFault> {
        self.remote_service_events.unsubscribe(host_id, service_id);
        Ok(())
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

    fn workspace_scm_query(
        &self,
        req: corvid_protocol::wire::WorkspaceScmQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceScmQueryResponse, corvid_protocol::ProtocolFault>
    {
        let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
        let endpoint = self.endpoint_for_workspace(&req.workspace_id, expected_host)?;
        self.run_on_endpoint(move || async move { endpoint.workspace_scm_query(req).await })
    }

    fn register_pane_resume(
        &self,
        caller_plugin_id: &str,
        req: corvid_protocol::wire::RegisterPaneResume,
    ) -> Result<(), ProtocolFault> {
        let host_id = Self::parse_expected_host(req.host_id.as_deref())?.ok_or_else(|| {
            ProtocolFault::new(
                "InvalidArgument",
                "host_id is required when registering pane resume through Desktop",
            )
        })?;
        let endpoint = self.endpoint_for_host(host_id)?;
        let control_req = corvid_protocol::wire::ControlRegisterPaneResume {
            plugin_id: caller_plugin_id.to_owned(),
            epoch: req.epoch,
            pane_id: req.pane_id,
            argv: req.argv,
            cwd: req.cwd,
            cwd_required: req.cwd_required,
            owner_pid: req.owner_pid,
        };
        self.run_on_endpoint(
            move || async move { endpoint.register_pane_resume(control_req).await },
        )
    }

    fn clear_pane_resume(
        &self,
        caller_plugin_id: &str,
        req: corvid_protocol::wire::ClearPaneResume,
    ) -> Result<(), ProtocolFault> {
        let host_id = Self::parse_expected_host(req.host_id.as_deref())?.ok_or_else(|| {
            ProtocolFault::new(
                "InvalidArgument",
                "host_id is required when clearing pane resume through Desktop",
            )
        })?;
        let endpoint = self.endpoint_for_host(host_id)?;
        let control_req = corvid_protocol::wire::ControlClearPaneResume {
            plugin_id: caller_plugin_id.to_owned(),
            epoch: req.epoch,
            pane_id: req.pane_id,
        };
        self.run_on_endpoint(move || async move { endpoint.clear_pane_resume(control_req).await })
    }

    fn open_plugin_pane(
        &self,
        caller_plugin_id: &str,
        req: OpenPluginPane,
    ) -> Result<PluginPaneOpened, ProtocolFault> {
        if let Some(ws_str) = req.workspace_id.as_deref().filter(|s| !s.is_empty()) {
            let expected_host = Self::parse_expected_host(req.host_id.as_deref())?;
            let ws_uuid = Uuid::parse_str(ws_str)
                .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
            match self
                .host_router
                .endpoint_for_workspace_with_host(ws_uuid, expected_host)
            {
                Ok(endpoint) => {
                    let control_req = corvid_protocol::wire::ControlOpenPluginPane {
                        plugin_id: caller_plugin_id.to_owned(),
                        view_kind: req.view_kind,
                        title: req.title,
                        state_json: req.state_json,
                        target: req.target,
                        host_id: req.host_id,
                        workspace_id: ws_str.to_owned(),
                        source_pane_id: req.source_pane_id,
                        split_axis: corvid_protocol::wire::SplitAxis::Horizontal as i32,
                    };
                    let opened = self.run_on_endpoint(move || async move {
                        endpoint.open_plugin_pane(control_req).await
                    })?;
                    if req.focus {
                        let _ = self.focus_pane_tx.try_send(opened.clone());
                    }
                    return Ok(opened);
                }
                Err(fault) if fault.code == "InvalidArgument" || fault.code == "HostMismatch" => {
                    return Err(fault);
                }
                Err(_) => {}
            }
        }

        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.open_pane_tx
            .try_send(OpenPluginPaneRequest {
                plugin_id: caller_plugin_id.to_owned(),
                req,
                reply: reply_tx,
            })
            .map_err(|_| ProtocolFault::new("Overloaded", "Desktop pane open queue is full"))?;
        reply_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| {
                ProtocolFault::new(
                    "TimedOut",
                    "timed out waiting for Desktop to open plugin pane",
                )
            })?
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

        let entities = vec![corvid_protocol::wire::SnapshotEntity {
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
                    program_status_observed_unix_ms: Some(1_000),
                    ..Default::default()
                },
            )),
        }];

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
        assert_eq!(terminal.program_status_observed_unix_ms, Some(1_000));
    }

    fn test_registry_with_static_command() -> ExtensionRegistry {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("agent-deck");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.agent-deck",
                "name": "Agent Deck",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "bundled",
                "kind": ["ui-surface", "background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "corvid-agent-deck" },
                "permissions": ["ui.commands", "ui.surface"],
                "contributions": {
                    "commands": [
                        { "id": "open-agents", "title": "Agents" }
                    ]
                }
            }"#,
        )
        .unwrap();
        let discovered = corvid_extension_host::discover_in_dirs(&[dir.path().to_path_buf()], &[]);
        ExtensionRegistry::from_discovered(discovered)
    }

    #[test]
    fn plugin_snapshot_shares_cached_rc_and_reflects_command_updates_without_registered_windows() {
        let state_dir = tempfile::tempdir().unwrap();
        let windows = DesktopWindows::new(state_dir.path().to_path_buf()).unwrap();
        assert!(windows.0.entries.borrow().is_empty());

        let registry = test_registry_with_static_command();
        let static_commands = registry.command_entries().to_vec();
        windows.set_plugin_snapshot(registry, static_commands);

        let first = windows.plugin_snapshot();
        let second = windows.plugin_snapshot();
        assert!(std::rc::Rc::ptr_eq(&first.registry, &second.registry));
        assert!(std::rc::Rc::ptr_eq(&first.commands, &second.commands));
        assert_eq!(first.commands.len(), 1);
        assert_eq!(first.commands[0].command_id, "open-agents");

        let mut updated = (*first.commands).clone();
        for (command_id, title) in [
            ("launch-claude", "Launch Claude Code"),
            ("launch-codex", "Launch Codex"),
            ("launch-antigravity", "Launch Antigravity"),
        ] {
            updated.push(corvid_extension_host::CommandEntryState {
                plugin_id: "corvid.ai-agents".to_owned(),
                plugin_name: "AI Agents".to_owned(),
                command_id: command_id.to_owned(),
                title: title.to_owned(),
                action_id: command_id.to_owned(),
            });
        }
        windows.update_plugin_commands(updated);

        let after_update = windows.plugin_snapshot();
        assert!(std::rc::Rc::ptr_eq(&first.registry, &after_update.registry));
        let ids: Vec<&str> = after_update
            .commands
            .iter()
            .map(|entry| entry.command_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "open-agents",
                "launch-claude",
                "launch-codex",
                "launch-antigravity",
            ]
        );
    }

    #[test]
    fn reset_plugin_commands_to_static_clears_dynamic_commands() {
        let state_dir = tempfile::tempdir().unwrap();
        let windows = DesktopWindows::new(state_dir.path().to_path_buf()).unwrap();

        let registry = test_registry_with_static_command();
        let static_commands = registry.command_entries().to_vec();
        windows.set_plugin_snapshot(registry, static_commands);

        let mut with_dynamic = (*windows.plugin_snapshot().commands).clone();
        with_dynamic.push(corvid_extension_host::CommandEntryState {
            plugin_id: "corvid.ai-agents".to_owned(),
            plugin_name: "AI Agents".to_owned(),
            command_id: "launch-claude".to_owned(),
            title: "Launch Claude Code".to_owned(),
            action_id: "launch-claude".to_owned(),
        });
        windows.update_plugin_commands(with_dynamic);
        assert_eq!(windows.plugin_snapshot().commands.len(), 2);

        windows.reset_plugin_commands_to_static();
        let after_reset = windows.plugin_snapshot();
        let ids: Vec<&str> = after_reset
            .commands
            .iter()
            .map(|entry| entry.command_id.as_str())
            .collect();
        assert_eq!(ids, vec!["open-agents"]);
    }

    #[test]
    fn hub_service_bridge_allowlist_restricts_services_methods_and_topics() {
        for method in [
            "get_snapshot",
            "list_providers",
            "list_launchable_providers",
            "resolve_provider",
            "pin_agent",
            "unpin_agent",
            "acknowledge_attention",
            "score_runs",
        ] {
            assert!(validate_hub_service_call("ai.agents.v1", method).is_ok());
        }

        for denied_service in ["code.guide.v1", "ai.sessions.v1", "custom.plugin.v1"] {
            let err = validate_hub_service_call(denied_service, "get_snapshot").unwrap_err();
            assert_eq!(err.code, "PermissionDenied");
            let sub_err = normalize_hub_service_topics(denied_service, Vec::new()).unwrap_err();
            assert_eq!(sub_err.code, "PermissionDenied");
        }

        for denied_method in ["claim_notifications", "launch_provider", "delete_all"] {
            let err = validate_hub_service_call("ai.agents.v1", denied_method).unwrap_err();
            assert_eq!(err.code, "PermissionDenied");
        }

        assert_eq!(
            normalize_hub_service_topics("ai.agents.v1", Vec::new()).unwrap(),
            vec!["agents.updated".to_owned()]
        );
        assert_eq!(
            normalize_hub_service_topics("ai.agents.v1", vec!["agents.updated".to_owned()])
                .unwrap(),
            vec!["agents.updated".to_owned()]
        );
        let topic_err =
            normalize_hub_service_topics("ai.agents.v1", vec!["internal.secret".to_owned()])
                .unwrap_err();
        assert_eq!(topic_err.code, "PermissionDenied");
    }
}
