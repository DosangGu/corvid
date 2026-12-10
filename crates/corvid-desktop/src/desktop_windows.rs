use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::view_state::ViewStore;
use corvid_client::view_state::windows::{WindowRegistry, WindowState};
use corvid_client::{ControlEndpoint, ControllerRequest, ControllerScope};
use corvid_companion::monitor::Scope;
use corvid_extension_host::{
    DiscoveredPlugin, ExtensionHostEvent, ExtensionHostSettings, ExtensionRegistry,
    ExtensionServer, ExtensionServerHandle, PluginSupervisor,
};
use corvid_hub::{
    HostSnapshot, HubActionHandler, HubAgentKey, HubAgentRecord, HubAttentionKey,
    HubAttentionRecord, HubHandle, HubServer, MAX_ATTENTION_PER_HOST,
};
use corvid_presentation::desktop_focus::{FocusRequest, serve_routed};
use gpui::{
    App, AppContext, Bounds, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowId,
    WindowOptions, px, size,
};
use uuid::Uuid;

use crate::terminal_session::{Destination, Inventory};
use crate::workspace_view::{Lifetime, WorkspaceView};

pub struct WindowLaunch {
    pub lifetime: Lifetime,
    pub store: ViewStore,
    pub destination: Option<Destination>,
    pub picker: bool,
}

struct Entry {
    state: Option<WindowState>,
    lifetime: Lifetime,
    handle: WindowHandle<WorkspaceView>,
}

#[derive(Clone)]
pub struct DesktopWindows(Rc<Inner>);

struct Inner {
    storage: WindowStorage,
    opening: Cell<usize>,
    settings: ExtensionHostSettings,
    entries: RefCell<HashMap<Uuid, Entry>>,
    quitting: Cell<bool>,
    applying: Cell<bool>,
    failed_replacement: RefCell<Option<std::path::PathBuf>>,
    ready_to_quit: Cell<bool>,
    closing: RefCell<Vec<watch::Receiver<()>>>,
    plugins: RefCell<Option<PluginServices>>,
    last_action_window: Cell<Option<WindowId>>,
}

struct PluginServices {
    hub_handle: HubHandle,
    hub_stop: Option<async_channel::Sender<()>>,
    hub_runtime_dir: PathBuf,
    extension_handle: ExtensionServerHandle,
    extension_stop: Option<async_channel::Sender<()>>,
    extension_runtime_dir: PathBuf,
    supervisor: std::sync::Arc<std::sync::Mutex<PluginSupervisor>>,
    supervisor_stop: Option<async_channel::Sender<()>>,
    host_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, ControlEndpoint>>>,
    window_hosts: HashMap<WindowId, Uuid>,
    workspace_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, (Uuid, ControlEndpoint)>>>,
}

type StorageOperation = Box<dyn FnOnce(&WindowRegistry) + Send>;

#[derive(Clone)]
struct WindowStorage(mpsc::Sender<StorageOperation>);

impl WindowStorage {
    fn start(registry: WindowRegistry) -> Result<Self> {
        let (sender, mut incoming) = mpsc::channel::<StorageOperation>(16);
        std::thread::Builder::new()
            .name("corvid-window-storage".into())
            .spawn(move || {
                while let Some(operation) = incoming.blocking_recv() {
                    operation(&registry);
                }
            })?;
        Ok(Self(sender))
    }

    fn request<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&WindowRegistry) -> Result<T> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let (reply, result) = oneshot::channel();
        self.0
            .try_send(Box::new(move |registry| {
                let _ = reply.send(operation(registry));
            }))
            .map_err(|_| anyhow::anyhow!("Desktop window storage is busy or stopped"))?;
        Ok(result)
    }

    fn close(&self, state: WindowState) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send_blocking(Box::new(move |registry| {
                let _ = reply.send(registry.close(state));
            }))
            .map_err(|_| anyhow::anyhow!("Desktop window storage stopped"))?;
        result
            .blocking_recv()
            .context("Desktop window storage stopped")?
    }
}

impl DesktopWindows {
    pub fn new(settings: ExtensionHostSettings) -> Result<Self> {
        let storage = WindowStorage::start(WindowRegistry::new(
            settings.state_dir().join("desktop-view"),
        ))?;
        Ok(Self(Rc::new(Inner {
            storage,
            opening: Cell::new(0),
            settings,
            entries: RefCell::new(HashMap::new()),
            quitting: Cell::new(false),
            applying: Cell::new(false),
            failed_replacement: RefCell::default(),
            ready_to_quit: Cell::new(false),
            closing: RefCell::new(Vec::new()),
            plugins: RefCell::new(None),
            last_action_window: Cell::new(None),
        })))
    }

    pub fn settings(&self) -> ExtensionHostSettings {
        if let Some(services) = self.0.plugins.borrow().as_ref() {
            self.0
                .settings
                .clone()
                .with_extension_runtime_dir(services.extension_runtime_dir.clone())
                .with_extension_auth_token(
                    services
                        .extension_handle
                        .get_or_issue_plugin_token(corvid_extension_host::AGENT_DECK_PLUGIN_ID),
                )
        } else {
            self.0.settings.clone()
        }
    }

    pub fn listen_for_deck(&self, cx: &mut App) -> Result<()> {
        let (requests, mut incoming) = mpsc::channel(8);
        let state = self.0.settings.state_dir().to_path_buf();
        corvid_async::task::worker("corvid-desktop-focus", move |runtime| {
            runtime.block_on(listen_for_deck(state, requests));
        })?;
        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Some((endpoint, request)) = incoming.recv().await {
                cx.update(|cx| windows.route_deck_focus(endpoint, request, cx));
            }
        })
        .detach();
        Ok(())
    }

    pub fn start_plugin_services(&self, cx: &mut App) -> Result<()> {
        if self.0.plugins.borrow().is_some() {
            return Ok(());
        }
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
        corvid_async::task::worker("corvid-hub-server", move |runtime| {
            if let Err(error) = runtime.block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx))) {
                eprintln!("Corvid Hub server stopped: {error:#}");
            }
        })?;

        let registry = ExtensionRegistry::discover_default(std::env::current_exe().ok().as_deref());
        let mut supervisor =
            PluginSupervisor::with_scope(corvid_extension_host::PluginScope::Local);
        let storage_dir = self.0.settings.state_dir().join("plugin-storage");
        let (ext_server, extension_handle, ext_events) = ExtensionServer::new_with_storage_dir(
            &ext_runtime_dir,
            &storage_dir,
            registry.clone(),
            hub_id,
            epoch,
        )?;
        extension_handle.set_hub(hub_handle.clone(), actions);
        supervisor.set_extension_handle(extension_handle.clone());
        let workspace_endpoints = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<
            Uuid,
            (Uuid, ControlEndpoint),
        >::new()));
        extension_handle.set_mediator(std::sync::Arc::new(DesktopMediator {
            workspace_endpoints: std::sync::Arc::clone(&workspace_endpoints),
        }));
        let (extension_stop, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        corvid_async::task::worker("corvid-ext-server", move |runtime| {
            if let Err(error) = runtime.block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx))) {
                eprintln!("Corvid Extension server stopped: {error:#}");
            }
        })?;

        let (supervisor_stop, supervisor_stop_rx) = async_channel::bounded::<()>(1);
        *self.0.plugins.borrow_mut() = Some(PluginServices {
            hub_handle,
            hub_stop: Some(hub_stop),
            hub_runtime_dir,
            extension_handle,
            extension_stop: Some(extension_stop),
            extension_runtime_dir: ext_runtime_dir,
            supervisor: std::sync::Arc::new(std::sync::Mutex::new(supervisor)),
            supervisor_stop: Some(supervisor_stop),
            host_endpoints,
            window_hosts: HashMap::new(),
            workspace_endpoints,
        });

        let windows = self.clone();
        cx.spawn(async move |cx| {
            let hub_ok = hub_ready_rx.recv().await.is_ok();
            let ext_ok = ext_ready_rx.recv().await.is_ok();
            if !hub_ok || !ext_ok {
                cx.update(|_| {
                    *windows.0.plugins.borrow_mut() = None;
                });
                return;
            }
            let bg_args = cx.update(|_| {
                let guard = windows.0.plugins.borrow();
                let services = guard.as_ref()?;
                let mut supervisor = services.supervisor.lock().expect("desktop supervisor lock");
                for (plugin_id, error) in supervisor.spawn_background_services(
                    &registry,
                    &services.extension_runtime_dir,
                    Some(&services.hub_runtime_dir),
                ) {
                    eprintln!("Could not start background plugin '{plugin_id}': {error:#}");
                }
                Some((
                    std::sync::Arc::clone(&services.supervisor),
                    services.extension_handle.clone(),
                    services.extension_runtime_dir.clone(),
                    services.hub_runtime_dir.clone(),
                ))
            });
            let Some((supervisor, extension_handle, ext_dir, hub_dir)) = bg_args else {
                return;
            };
            let bg = cx.background_executor().clone();
            let bg_timer = bg.clone();
            bg.spawn(async move {
                loop {
                    let stop = supervisor_stop_rx.recv();
                    let timer = bg_timer.timer(std::time::Duration::from_secs(2));
                    corvid_async::select! {
                        _ = stop => break,
                        _ = timer => {}
                    }
                    let live_registry = extension_handle.registry_clone();
                    let mut guard = supervisor.lock().expect("desktop supervisor lock");
                    for (plugin_id, error) in
                        guard.spawn_background_services(&live_registry, &ext_dir, Some(&hub_dir))
                    {
                        eprintln!("Could not restart background plugin '{plugin_id}': {error:#}");
                    }
                }
            })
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
                cx.update(|cx| windows.route_plugin_focus(host_id, remote_epoch, run_id, cx));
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
            let bg = cx.background_executor().clone();
            bg.spawn(async move {
                while let Some(key) = ack_rx.recv().await {
                    let Ok(attention) = Uuid::parse_str(&key.attention_id) else {
                        continue;
                    };
                    let endpoint = ack_endpoints
                        .lock()
                        .expect("desktop host_endpoints lock")
                        .get(&key.host_id)
                        .cloned();
                    let Some(endpoint) = endpoint else {
                        continue;
                    };
                    let run = key.agent_run_id;
                    let scope = ControllerScope {
                        controller_id: Uuid::new_v4().to_string(),
                        host_id: key.host_id.to_string(),
                        server_epoch: key.epoch.to_string(),
                    };
                    let _ = corvid_async::task::worker("corvid-hub-ack", move |runtime| {
                        let _ = runtime.block_on(endpoint.controller(
                            &scope,
                            Uuid::new_v4().to_string(),
                            ControllerRequest::Acknowledge { run, attention },
                        ));
                    });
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
        epoch: Uuid,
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
            .expect("desktop host_endpoints lock")
            .insert(host_id, endpoint.clone());
        {
            let mut ws_map = services.workspace_endpoints.lock().unwrap();
            ws_map.retain(|_, (owner_host, _)| *owner_host != host_id);
            for ws in &inventory.workspaces {
                if let Ok(ws_id) = Uuid::parse_str(&ws.workspace_id) {
                    ws_map.insert(ws_id, (host_id, endpoint.clone()));
                }
            }
        }
        services.hub_handle.upsert_host_snapshot(
            host_id,
            label,
            inventory_to_hub_snapshot(host_id, epoch, inventory),
        );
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

    pub fn sandbox_statuses(&self) -> HashMap<String, corvid_extension_host::SandboxStatus> {
        self.0
            .plugins
            .borrow()
            .as_ref()
            .map(|services| {
                services
                    .supervisor
                    .lock()
                    .expect("desktop supervisor lock")
                    .sandbox_statuses()
            })
            .unwrap_or_default()
    }

    pub fn invoke_external_plugin_action(
        &self,
        window_id: WindowId,
        plugin: &DiscoveredPlugin,
        action_id: &str,
    ) -> Result<()> {
        self.0.last_action_window.set(Some(window_id));
        let mut guard = self.0.plugins.borrow_mut();
        let services = guard
            .as_mut()
            .context("Desktop plugin services are unavailable")?;
        let delivered = services
            .extension_handle
            .invoke_or_queue_action(&plugin.manifest.id, action_id.to_owned())?;
        if !delivered {
            services
                .supervisor
                .lock()
                .expect("desktop supervisor lock")
                .spawn_plugin(
                    plugin,
                    &services.extension_runtime_dir,
                    Some(&services.hub_runtime_dir),
                )?;
        }
        Ok(())
    }

    pub fn reload_plugins(&self, cx: &mut App) -> Result<ExtensionRegistry> {
        let registry = ExtensionRegistry::discover_default(std::env::current_exe().ok().as_deref());
        if let Some(services) = self.0.plugins.borrow_mut().as_mut() {
            services.extension_handle.replace_registry(registry);
            let live_registry = services.extension_handle.registry_clone();
            for (plugin_id, error) in services
                .supervisor
                .lock()
                .expect("desktop supervisor lock")
                .reconcile(
                    &live_registry,
                    &services.extension_runtime_dir,
                    Some(&services.hub_runtime_dir),
                )
            {
                eprintln!("Could not reconcile plugin '{plugin_id}': {error:#}");
            }
        }
        let live = self.current_extensions();
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        if !handles.is_empty() {
            let updated = live.clone();
            cx.defer(move |cx| {
                for handle in handles {
                    let registry = updated.clone();
                    let _ = handle.update(cx, |view, _, cx| {
                        view.apply_plugin_registry_reload(registry, cx);
                    });
                }
            });
        }
        Ok(live)
    }

    fn handle_extension_event(&self, event: ExtensionHostEvent, cx: &mut App) {
        match event {
            ExtensionHostEvent::ToolbarUpserted(item) => {
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
                    let item = item.clone();
                    let _ = handle.update(cx, |view, _, cx| {
                        view.apply_plugin_toolbar_upsert(item, cx);
                    });
                }
            }
            ExtensionHostEvent::ToolbarRemoved { plugin_id, item_id } => {
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
                    let plugin_id = plugin_id.clone();
                    let item_id = item_id.clone();
                    let _ = handle.update(cx, |view, _, cx| {
                        view.apply_plugin_toolbar_remove(&plugin_id, &item_id, cx);
                    });
                }
            }
            ExtensionHostEvent::FocusRequested {
                host_id,
                remote_epoch,
                agent_run_id: Some(run_id),
                ..
            } => {
                self.route_plugin_focus(host_id, remote_epoch, run_id, cx);
            }
            ExtensionHostEvent::LauncherPresented(launcher) => {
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
                    let _ = handle.update(cx, |view, window, cx| {
                        view.open_plugin_launcher(launcher, window, cx);
                    });
                }
            }
            ExtensionHostEvent::SessionRestoreRequested(req) => {
                let mode = corvid_protocol::wire::AgentRestoreMode::try_from(req.mode)
                    .unwrap_or(corvid_protocol::wire::AgentRestoreMode::Resume);
                let handles: Vec<_> = self
                    .0
                    .entries
                    .borrow()
                    .values()
                    .map(|entry| entry.handle)
                    .collect();
                for handle in handles {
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
            ExtensionHostEvent::FocusRequested { .. }
            | ExtensionHostEvent::PluginConnected { .. }
            | ExtensionHostEvent::PluginDisconnected { .. } => {}
        }
    }

    fn route_plugin_focus(
        &self,
        host_id: Uuid,
        remote_epoch: Uuid,
        agent_run_id: Uuid,
        cx: &mut App,
    ) {
        let endpoint = self.0.plugins.borrow().as_ref().and_then(|services| {
            services
                .host_endpoints
                .lock()
                .expect("desktop host_endpoints lock")
                .get(&host_id)
                .cloned()
        });
        let Some(endpoint) = endpoint else {
            return;
        };
        let (result, _) = oneshot::channel();
        self.route_deck_focus(
            endpoint,
            FocusRequest {
                run: corvid_protocol::wire::PresentedRunKey {
                    host_id: host_id.to_string(),
                    remote_epoch: remote_epoch.to_string(),
                    agent_run_id: agent_run_id.to_string(),
                },
                result: result.into(),
            },
            cx,
        );
    }

    fn route_deck_focus(&self, endpoint: ControlEndpoint, request: FocusRequest, cx: &mut App) {
        if self.0.quitting.get() || request.result.is_closed() {
            return;
        }
        if self.0.entries.borrow().is_empty() {
            if self.0.opening.get() != 0 {
                let _ = request
                    .result
                    .send(Err("Desktop is opening a window. Try again.".into()));
                return;
            }
            let allocation = self.0.storage.request(WindowRegistry::create);
            let windows = self.clone();
            self.complete_open(allocation, cx, move |state, cx| {
                if let Err(error) = state.and_then(|state| windows.open(state, None, true, cx)) {
                    let _ = request
                        .result
                        .send(Err("Could not open a Desktop window.".into()));
                    eprintln!("Could not open a Desktop window: {error:#}");
                    return;
                }
                windows.route_deck_focus(endpoint, request, cx);
            });
            return;
        }
        let active = cx.active_window().map(|window| window.window_id());
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .iter()
            .map(|(id, entry)| (*id, entry.handle))
            .collect();
        let target = handles
            .into_iter()
            .filter_map(|(id, handle)| {
                let rank = handle
                    .update(cx, |view, _, _| view.deck_focus_rank(&request.run))
                    .ok()?;
                Some(((rank, active == Some(handle.window_id()), id), handle))
            })
            .max_by_key(|(priority, _)| *priority);
        if let Some((_, handle)) = target {
            let _ = handle.update(cx, |view, window, cx| {
                view.route_deck_focus(endpoint, request, window, cx)
            });
        } else {
            let _ = request
                .result
                .send(Err("No Desktop window is available.".into()));
        }
    }

    pub fn apply_update(
        &self,
        apply: impl FnOnce() -> Result<corvid_update::Installed> + Send + 'static,
        applied: impl FnOnce(Result<corvid_update::Installed>, &mut App) + 'static,
        restart_failed: impl FnOnce(anyhow::Error, &mut App) + 'static,
        cx: &mut App,
    ) {
        if self.0.applying.replace(true) {
            applied(
                Err(anyhow::anyhow!("Another Desktop update is being applied")),
                cx,
            );
            return;
        }

        let windows = self.clone();
        let install = cx.background_executor().spawn(async move { apply() });
        cx.spawn(async move |cx| {
            let result = install.await;
            windows.0.applying.set(false);
            let replacement = result.as_ref().ok().cloned();
            cx.update(move |cx| {
                applied(result, cx);
                if let Some(installed) = replacement {
                    windows.restart(Rc::new(installed), restart_failed, cx);
                }
            });
        })
        .detach();
    }

    pub fn watch_installed_version(&self, cx: &mut App) {
        let Ok(Some(install)) = corvid_update::Installation::detect() else {
            return;
        };
        if install.root.is_none() {
            return;
        }
        if let Err(error) = install.resume_retirement() {
            eprintln!("Could not resume Corvid cleanup: {error:#}");
        }
        let windows = self.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            loop {
                executor.timer(std::time::Duration::from_secs(3)).await;
                let install = install.clone();
                let (replacement, pending) = executor
                    .spawn(async move {
                        (
                            install.selected_replacement(),
                            install.pending_retirement().is_some_and(|p| p.is_file()),
                        )
                    })
                    .await;
                cx.update(|cx| {
                    for entry in windows.0.entries.borrow().values() {
                        let _ = entry
                            .handle
                            .update(cx, |view, _, cx| view.show_pending_cleanup(pending, cx));
                    }
                    if let Ok(Some(next)) = replacement
                        && !windows.0.applying.get()
                        && !windows.0.quitting.get()
                        && windows.0.failed_replacement.borrow().as_ref() != Some(&next.executable)
                    {
                        windows.restart(
                            Rc::new(next),
                            |e, _| eprintln!("Could not switch Desktop versions: {e:#}"),
                            cx,
                        );
                    }
                });
            }
        })
        .detach();
    }

    pub fn restore(
        &self,
        destination: Option<Destination>,
        ready_dir: Option<std::path::PathBuf>,
        window_ids: Vec<Uuid>,
        cx: &mut App,
    ) {
        let daemon_env = daemon_startup_env();
        let requested = destination;
        let restored = self.0.storage.request(move |registry| {
            if !window_ids.is_empty() {
                return window_ids
                    .into_iter()
                    .map(|id| {
                        let state = registry.reclaim(id)?;
                        let (dest, picker) =
                            plan_reclaimed_window(state.store.last().is_some(), daemon_env);
                        Ok((state, dest, picker))
                    })
                    .collect();
            }
            let mut states = registry.restore()?;
            if let Some(destination) = requested {
                let target = destination.saved_target();
                let existing = states.iter().position(|state| {
                    state.store.for_target(&target).is_some()
                        || (state.first_launch && state.store.last().is_none())
                });
                let state = match existing {
                    Some(index) => states.remove(index),
                    None => registry.create()?,
                };
                return Ok(vec![(state, Some(destination), false)]);
            }
            if states.is_empty() {
                let (dest, picker) = plan_new_window(daemon_env);
                return Ok(vec![(registry.create()?, dest, picker)]);
            }
            Ok(states
                .into_iter()
                .map(|state| {
                    let (dest, picker) = plan_restored_window(
                        state.first_launch,
                        state.store.last().is_some(),
                        daemon_env,
                    );
                    (state, dest, picker)
                })
                .collect())
        });
        let windows = self.clone();
        self.complete_open(restored, cx, move |states, cx| {
            let result = states.and_then(|states| {
                for (state, destination, picker) in states {
                    windows.open(state, destination, picker, cx)?;
                }
                if let Some(path) = ready_dir {
                    anyhow::ensure!(
                        path.parent() == Some(std::env::temp_dir().as_path())
                            && path.file_name().is_some_and(|n| n
                                .to_string_lossy()
                                .starts_with("corvid-desktop-ready-")),
                        "invalid Desktop startup acknowledgment directory"
                    );
                    if let Err(error) = std::fs::File::create_new(path.join("ready")) {
                        // A slow macOS launch can finish after the relaunch helper
                        // reports its timeout and disposes of the receipt directory.
                        if !cfg!(target_os = "macos")
                            || error.kind() != std::io::ErrorKind::NotFound
                        {
                            return Err(error.into());
                        }
                    }
                }
                Ok(())
            });
            if let Err(error) = result {
                eprintln!("Could not restore Desktop windows: {error:#}");
                windows.quit(cx);
            }
        });
    }

    pub fn new_window(&self, cx: &mut App, failed: impl FnOnce(anyhow::Error, &mut App) + 'static) {
        if self.0.quitting.get() {
            return;
        }
        let (destination, picker) = plan_new_window(daemon_startup_env());
        let created = self.0.storage.request(WindowRegistry::create);
        let windows = self.clone();
        self.complete_open(created, cx, move |state, cx| {
            if let Err(error) = state.and_then(|state| windows.open(state, destination, picker, cx))
            {
                failed(error, cx);
            }
        });
    }

    fn complete_open<T: 'static>(
        &self,
        request: Result<oneshot::Receiver<Result<T>>>,
        cx: &mut App,
        complete: impl FnOnce(Result<T>, &mut App) + 'static,
    ) {
        let request = match request {
            Ok(request) => request,
            Err(error) => {
                complete(Err(error), cx);
                return;
            }
        };
        self.0.opening.set(self.0.opening.get() + 1);
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let result = request
                .await
                .context("Desktop window storage stopped")
                .and_then(|result| result);
            cx.update(|cx| {
                windows.0.opening.set(windows.0.opening.get() - 1);
                if !windows.0.quitting.get() {
                    complete(result, cx);
                }
            });
        })
        .detach();
    }

    fn open(
        &self,
        state: WindowState,
        destination: Option<Destination>,
        picker: bool,
        cx: &mut App,
    ) -> Result<()> {
        let id = state.id;
        let lifetime = Lifetime::default();
        let launch = WindowLaunch {
            lifetime: lifetime.clone(),
            store: state.store.clone(),
            destination,
            picker,
        };
        // TODO: Restore Desktop window placement
        // Persist bounds separately from workspace navigation and validate them against the current monitor layout before applying them.
        // Issue URL: https://github.com/DosangGu/corvid/issues/49
        let bounds = Bounds::centered(None, size(px(1080.), px(680.)), cx);
        let options = WindowOptions {
            app_id: Some(crate::app_icon::APP_ID.into()),
            titlebar: Some(TitlebarOptions {
                title: Some("Corvid Desktop".into()),
                appears_transparent: cfg!(any(windows, target_os = "macos")),
                traffic_light_position: cfg!(target_os = "macos")
                    .then(|| gpui::point(px(12.), px(13.))),
            }),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(900.), px(620.))),
            ..Default::default()
        };
        let manager = self.clone();
        let handle = cx.open_window(options, move |window, cx| {
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Desktop icon: {error}");
            }
            let closing = manager.clone();
            window.on_window_should_close(cx, move |_, cx| closing.close(id, cx));
            cx.new(|cx| WorkspaceView::new(launch, manager, window, cx))
        })?;
        self.0.entries.borrow_mut().insert(
            id,
            Entry {
                state: Some(state),
                lifetime,
                handle,
            },
        );
        Ok(())
    }

    fn close(&self, id: Uuid, cx: &mut App) -> bool {
        if self.0.quitting.get() {
            return self.0.ready_to_quit.get();
        }
        if !cfg!(target_os = "macos") && self.0.entries.borrow().len() == 1 {
            // X11 invokes this callback while borrowing its platform state.
            let windows = self.clone();
            cx.spawn(async move |cx| {
                cx.update(|cx| windows.quit(cx));
            })
            .detach();
            return false;
        }
        let Some(mut entry) = self.0.entries.borrow_mut().remove(&id) else {
            return true;
        };
        self.clear_window_hub_host(entry.handle.window_id());
        let storage = self.0.storage.clone();
        let state = entry.state.take();
        let closing = entry.lifetime.start_shutdown(move || {
            if let Some(state) = state
                && let Err(error) = storage.close(state)
            {
                eprintln!("Could not remove closed Desktop window: {error:#}");
            }
        });
        let mut pending = self.0.closing.borrow_mut();
        pending.retain(|closed| closed.has_changed().is_ok());
        pending.push(closing);
        true
    }

    pub fn quit(&self, cx: &mut App) {
        if self.0.quitting.replace(true) {
            return;
        }
        let pending = self.start_shutdown();
        let windows = self.clone();
        cx.spawn(async move |cx| {
            wait_for_shutdown(pending).await;
            cx.update(|cx| windows.quit_after_shutdown(cx));
        })
        .detach();
    }

    fn quit_after_shutdown(&self, cx: &App) {
        self.0.ready_to_quit.set(true);
        cx.quit();
    }

    #[cfg(target_os = "macos")]
    pub fn close_active(&self, cx: &mut App) {
        if let Some(active) = cx.active_window() {
            let _ = active.update(cx, |_, window, cx| self.close_window(window, cx));
        }
    }

    pub fn close_window(&self, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        let id = self
            .0
            .entries
            .borrow()
            .iter()
            .find(|(_, entry)| entry.handle.window_id() == handle.window_id())
            .map(|(id, _)| *id);
        if let Some(id) = id
            && self.close(id, cx)
        {
            window.remove_window();
        }
    }

    pub fn start_shutdown(&self) -> Vec<watch::Receiver<()>> {
        self.0.quitting.set(true);
        if let Some(mut services) = self.0.plugins.borrow_mut().take() {
            services.supervisor_stop.take();
            let notified = services.extension_handle.retire_all();
            let grace = if notified.is_empty() {
                std::time::Duration::ZERO
            } else {
                std::time::Duration::from_millis(200)
            };
            services.hub_stop.take();
            services.extension_stop.take();
            services
                .supervisor
                .lock()
                .expect("desktop supervisor lock")
                .shutdown_all_graceful(grace);
        }
        let mut pending = self.0.closing.borrow().clone();
        pending.extend(
            self.0
                .entries
                .borrow()
                .values()
                .map(|entry| entry.lifetime.start_shutdown(|| {})),
        );
        pending
    }

    pub fn restart(
        &self,
        installed: Rc<corvid_update::Installed>,
        failed: impl FnOnce(anyhow::Error, &mut App) + 'static,
        cx: &mut App,
    ) {
        if self.0.quitting.replace(true) {
            return;
        }
        let pending = self.start_shutdown();
        let windows = self.clone();
        let installed = (*installed).clone();
        let ids: Vec<_> = self
            .0
            .entries
            .borrow()
            .keys()
            .map(ToString::to_string)
            .collect();
        let args = vec![
            std::ffi::OsString::from("--state-dir"),
            self.0.settings.state_dir().to_path_buf().into_os_string(),
        ];
        #[cfg(windows)]
        let args = args.into_iter().chain([
            "--pipe-instance".into(),
            self.0.settings.pipe_instance().into(),
        ]);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            wait_for_shutdown(pending).await;
            cx.update(|_| {
                for entry in windows.0.entries.borrow_mut().values_mut() {
                    entry.state.take();
                }
            });
            let target = installed.executable.clone();
            let started = executor
                .spawn(async move { installed.start_desktop_restoring(args, &ids) })
                .await;
            cx.update(|cx| {
                if let Err(error) = windows.finish_restart(started, cx) {
                    *windows.0.failed_replacement.borrow_mut() = Some(target);
                    failed(error, cx);
                }
            });
        })
        .detach();
    }

    fn finish_restart(&self, started: Result<()>, cx: &mut App) -> Result<()> {
        match started {
            Ok(()) => {
                self.quit_after_shutdown(cx);
                Ok(())
            }
            Err(error) => {
                let ids: Vec<_> = self.0.entries.borrow().keys().copied().collect();
                let reclaimed = self.0.storage.request(move |registry| {
                    Ok(ids
                        .into_iter()
                        .map(|id| (id, registry.reclaim(id)))
                        .collect::<Vec<_>>())
                });
                let windows = self.clone();
                cx.spawn(async move |cx| {
                    let states = match reclaimed {
                        Ok(reclaimed) => reclaimed
                            .await
                            .context("Desktop window storage stopped")
                            .and_then(|result| result),
                        Err(error) => Err(error),
                    };
                    cx.update(|cx| windows.resume_windows(states, cx));
                })
                .detach();
                Err(error)
            }
        }
    }
    fn resume_windows(&self, states: Result<Vec<(Uuid, Result<WindowState>)>>, cx: &mut App) {
        self.0.quitting.set(false);
        let states = match states {
            Ok(states) => states,
            Err(error) => {
                eprintln!("Could not reclaim Desktop windows: {error:#}");
                self.quit(cx);
                return;
            }
        };
        for (id, state) in states {
            let handle = {
                let mut entries = self.0.entries.borrow_mut();
                let Some(entry) = entries.get_mut(&id) else {
                    continue;
                };
                match state {
                    Ok(state) => {
                        entry.state = Some(state);
                        Ok(entry.handle)
                    }
                    Err(error) => {
                        eprintln!("Could not resume Desktop window: {error:#}");
                        let handle = entry.handle;
                        entries.remove(&id);
                        Err(handle)
                    }
                }
            };
            match handle {
                Ok(handle) => {
                    let _ = handle.update(cx, |view, window, cx| view.resume(window, cx));
                }
                Err(handle) => {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
        }
        if self.0.entries.borrow().is_empty() {
            self.quit(cx);
        }
    }
}

pub async fn wait_for_shutdown(pending: Vec<watch::Receiver<()>>) {
    for mut shutdown in pending {
        let _ = shutdown.changed().await;
    }
}

fn daemon_startup_env() -> bool {
    std::env::var_os("CORVID_RUNTIME_DIR").is_some()
}

fn plan_new_window(daemon_env: bool) -> (Option<Destination>, bool) {
    if daemon_env {
        (None, true)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

fn plan_restored_window(
    first_launch: bool,
    has_saved: bool,
    daemon_env: bool,
) -> (Option<Destination>, bool) {
    if daemon_env {
        (None, !first_launch && !has_saved)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

fn plan_reclaimed_window(has_saved: bool, daemon_env: bool) -> (Option<Destination>, bool) {
    if has_saved {
        (None, false)
    } else if daemon_env {
        (None, true)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

async fn listen_for_deck(
    state: std::path::PathBuf,
    requests: mpsc::Sender<(ControlEndpoint, FocusRequest)>,
) {
    let mut listeners = HashMap::new();
    loop {
        if let Ok(scopes) = corvid_companion::monitor::discover(&state) {
            let mut current = HashMap::new();
            for scope in scopes {
                let controller = scope.config.controller_id;
                if current.contains_key(&controller) {
                    continue;
                }
                let listener = match listeners.remove(&controller) {
                    Some(listener)
                        if !corvid_async::task::JoinHandle::<()>::is_finished(&listener) =>
                    {
                        listener
                    }
                    _ => corvid_async::task::spawn(serve_deck_scope(scope, requests.clone())),
                };
                current.insert(controller, listener);
            }
            for listener in listeners.into_values() {
                listener.abort();
            }
            listeners = current;
        }
        corvid_async::select! {
            _ = requests.closed() => break,
            _ = corvid_async::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
}

async fn serve_deck_scope(scope: Scope, requests: mpsc::Sender<(ControlEndpoint, FocusRequest)>) {
    let (focus, mut incoming) = mpsc::channel::<FocusRequest>(1);
    let listener = serve_routed(scope.config.host_id, scope.config.controller_id, focus);
    corvid_async::pin!(listener);
    loop {
        corvid_async::select! {
            _ = &mut listener => break,
            _ = requests.closed() => break,
            request = incoming.recv() => {
                let Some(request) = request else { break };
                match scope.control_endpoint() {
                    Ok(endpoint) => {
                        if let Err(error) = requests.try_send((endpoint, request)) {
                            let (_, request) = error.into_inner();
                            let _ = request.result.send(Err("Desktop is busy. Try again.".into()));
                        }
                    }
                    Err(_) => {
                        let _ = request.result.send(Err("Could not read the agent host connection.".into()));
                    }
                }
            }
        }
    }
}

struct DesktopHubActions {
    focus_tx: mpsc::Sender<(Uuid, Uuid, Uuid)>,
    ack_tx: mpsc::Sender<HubAttentionKey>,
    host_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, ControlEndpoint>>>,
}

impl HubActionHandler for DesktopHubActions {
    fn focus_agent(&self, key: HubAgentKey) -> std::result::Result<(), (String, String)> {
        self.focus_tx
            .try_send((key.host_id, key.epoch, key.agent_run_id))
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
            .expect("desktop host_endpoints lock")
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
        .expect("desktop host_endpoints lock")
        .remove(&host_id);
    services
        .workspace_endpoints
        .lock()
        .expect("desktop workspace_endpoints lock")
        .retain(|_, (owner_host, _)| *owner_host != host_id);
}

fn inventory_to_hub_snapshot(host_id: Uuid, epoch: Uuid, inventory: &Inventory) -> HostSnapshot {
    let mut pane_titles: HashMap<Uuid, String> = HashMap::new();
    for workspace in &inventory.workspaces {
        for tab in &workspace.tabs {
            for node in &tab.nodes {
                if let Some(corvid_protocol::wire::layout_node_state::Body::PaneId(pane)) =
                    &node.body
                    && let Ok(pane_uuid) = Uuid::parse_str(pane)
                {
                    let title = if tab.nodes.len() == 1 {
                        tab.manual_name.as_deref().unwrap_or(&node.title)
                    } else {
                        &node.title
                    };
                    let trimmed = title.trim();
                    if !trimmed.is_empty() {
                        pane_titles.insert(pane_uuid, trimmed.to_owned());
                    }
                }
            }
        }
    }
    let mut agents = BTreeMap::new();
    for agent in &inventory.agents {
        if agent.parent_run_id.is_some() {
            continue;
        }
        let Ok(agent_run_id) = Uuid::parse_str(&agent.agent_run_id) else {
            continue;
        };
        let Ok(terminal_id) = Uuid::parse_str(&agent.terminal_id) else {
            continue;
        };
        let Some(loc) = &agent.location else {
            continue;
        };
        let (Ok(workspace_id), Ok(tab_id), Ok(pane_id)) = (
            Uuid::parse_str(&loc.workspace_id),
            Uuid::parse_str(&loc.tab_id),
            Uuid::parse_str(&loc.pane_id),
        ) else {
            continue;
        };
        let program_status = inventory
            .terminals
            .iter()
            .find(|t| t.terminal_id == agent.terminal_id)
            .and_then(|t| t.program_status.clone());
        let key = HubAgentKey {
            host_id,
            epoch,
            agent_run_id,
        };
        agents.insert(
            key,
            HubAgentRecord {
                key,
                terminal_id,
                workspace_id,
                tab_id,
                pane_id,
                provider: agent.provider,
                provider_id: agent.provider_id.clone(),
                badge: agent.badge,
                pending_requests: agent.pending_requests,
                unverified_requests: agent.unverified_requests,
                terminal_available: agent.terminal_available,
                session_title: pane_titles.get(&pane_id).cloned(),
                program_status,
                last_observed_unix_ms: agent.prompt_observed_unix_ms,
                response_observed_unix_ms: agent.response_observed_unix_ms,
            },
        );
    }
    let mut attention = BTreeMap::new();
    for alert in &inventory.attention {
        if attention.len() >= MAX_ATTENTION_PER_HOST {
            break;
        }
        if alert.acknowledged_unix_ms.is_some() {
            continue;
        }
        let Ok(agent_run_id) = Uuid::parse_str(&alert.agent_run_id) else {
            continue;
        };
        let agent_key = HubAgentKey {
            host_id,
            epoch,
            agent_run_id,
        };
        let Some(agent) = agents.get(&agent_key) else {
            continue;
        };
        let key = HubAttentionKey {
            host_id,
            epoch,
            agent_run_id,
            attention_id: alert.attention_id.clone(),
        };
        attention.insert(
            key.clone(),
            HubAttentionRecord {
                key,
                reason: alert.reason,
                created_unix_ms: alert.created_unix_ms,
                provider: agent.provider,
                provider_id: agent.provider_id.clone(),
                session_title: agent.session_title.clone(),
                acknowledged: false,
            },
        );
    }
    HostSnapshot {
        epoch,
        sequence: inventory.sequence,
        agents,
        attention,
    }
}

struct DesktopMediator {
    workspace_endpoints: std::sync::Arc<std::sync::Mutex<HashMap<Uuid, (Uuid, ControlEndpoint)>>>,
}

impl DesktopMediator {
    fn endpoint_for_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<ControlEndpoint, corvid_protocol::ProtocolFault> {
        let ws_uuid = Uuid::parse_str(workspace_id).map_err(|_| {
            corvid_protocol::ProtocolFault::new("InvalidArgument", "invalid workspace_id")
        })?;
        self.workspace_endpoints
            .lock()
            .unwrap()
            .get(&ws_uuid)
            .map(|(_, endpoint)| endpoint.clone())
            .ok_or_else(|| {
                corvid_protocol::ProtocolFault::new("NotFound", "workspace host is not connected")
            })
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

    fn run_on_endpoint<T>(
        &self,
        workspace_id: &str,
        fut: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T, corvid_protocol::ProtocolFault> {
        let _ = workspace_id;
        let runtime = compio::runtime::Runtime::new().map_err(|err| {
            corvid_protocol::ProtocolFault::new("Internal", &format!("runtime init failed: {err}"))
        })?;
        runtime.block_on(fut).map_err(Self::map_err)
    }
}

impl corvid_extension_host::ExtensionHostMediator for DesktopMediator {
    fn workspace_read_file(
        &self,
        req: corvid_protocol::wire::WorkspaceReadFileRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceReadFileResponse, corvid_protocol::ProtocolFault>
    {
        let endpoint = self.endpoint_for_workspace(&req.workspace_id)?;
        let ws_id = req.workspace_id.clone();
        self.run_on_endpoint(
            &ws_id,
            async move { endpoint.workspace_read_file(req).await },
        )
    }

    fn workspace_list_dir(
        &self,
        req: corvid_protocol::wire::WorkspaceListDirRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceListDirResponse, corvid_protocol::ProtocolFault>
    {
        let endpoint = self.endpoint_for_workspace(&req.workspace_id)?;
        let ws_id = req.workspace_id.clone();
        self.run_on_endpoint(
            &ws_id,
            async move { endpoint.workspace_list_dir(req).await },
        )
    }

    fn workspace_git_query(
        &self,
        req: corvid_protocol::wire::WorkspaceGitQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceGitQueryResponse, corvid_protocol::ProtocolFault>
    {
        let endpoint = self.endpoint_for_workspace(&req.workspace_id)?;
        let ws_id = req.workspace_id.clone();
        self.run_on_endpoint(
            &ws_id,
            async move { endpoint.workspace_git_query(req).await },
        )
    }

    fn scm_pr_query(
        &self,
        req: corvid_protocol::wire::ScmPrQueryRequest,
    ) -> Result<corvid_protocol::wire::ScmPrQueryResponse, corvid_protocol::ProtocolFault> {
        let endpoint = self.endpoint_for_workspace(&req.workspace_id)?;
        let ws_id = req.workspace_id.clone();
        self.run_on_endpoint(&ws_id, async move { endpoint.scm_pr_query(req).await })
    }
}

#[cfg(test)]
mod startup_plan_tests {
    use super::*;

    #[test]
    fn normal_startup_always_opens_local_direct_without_picker() {
        assert_eq!(
            plan_new_window(false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(true, false, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(false, true, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(false, false, false),
            (Some(Destination::DirectLocal), false)
        );
    }

    #[test]
    fn update_restore_preserves_saved_daemon_view_and_falls_back_to_local_direct() {
        assert_eq!(plan_reclaimed_window(true, false), (None, false));
        assert_eq!(
            plan_reclaimed_window(false, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(plan_reclaimed_window(true, true), (None, false));
        assert_eq!(plan_reclaimed_window(false, true), (None, true));
    }

    #[test]
    fn daemon_env_preserves_picker_and_restore_semantics() {
        assert_eq!(plan_new_window(true), (None, true));
        assert_eq!(plan_restored_window(true, false, true), (None, false));
        assert_eq!(plan_restored_window(false, false, true), (None, true));
        assert_eq!(plan_restored_window(false, true, true), (None, false));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn applied_update_restarts_after_the_initiating_view_is_gone() -> Result<()> {
        let package = tempfile::tempdir()?;
        std::fs::write(package.path().join("package.json"), "{}")?;
        let desktop = package.path().join("corvid-desktop");
        std::fs::write(&desktop, "#!/bin/sh\n: > \"${0%/*}/restarted\"\n")?;
        std::fs::set_permissions(&desktop, std::fs::Permissions::from_mode(0o700))?;
        let cli = package.path().join("corvid");
        let windows =
            DesktopWindows::new(ExtensionHostSettings::from(package.path().join("state")))?;
        let timed_out = Rc::new(Cell::new(false));
        let expired = timed_out.clone();

        gpui_platform::headless().run(move |cx| {
            let owner = cx.new(|_| ());
            let view = owner.downgrade();
            windows.apply_update(
                move || {
                    Ok(corvid_update::Installed {
                        executable: cli,
                        message: String::new(),
                    })
                },
                move |result, _| {
                    assert!(view.upgrade().is_none());
                    assert!(result.is_ok());
                },
                |error, _| panic!("restart failed: {error:#}"),
                cx,
            );
            drop(owner);

            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                expired.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(!timed_out.get(), "Desktop did not quit after restarting");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !package.path().join("restarted").exists() {
            assert!(Instant::now() < deadline, "replacement Desktop did not run");
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn converts_desktop_inventory_into_hub_snapshot() {
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();

        let inventory = Inventory {
            workspaces: Vec::new(),
            terminals: vec![corvid_protocol::wire::TerminalState {
                terminal_id: terminal_id.to_string(),
                ..Default::default()
            }],
            agents: vec![corvid_protocol::wire::AgentInfo {
                agent_run_id: run_id.to_string(),
                terminal_id: terminal_id.to_string(),
                provider: corvid_protocol::wire::AgentProvider::Terminal as i32,
                provider_id: Some("aider".into()),
                badge: corvid_protocol::wire::AgentBadge::NeedsInput as i32,
                pending_requests: 1,
                terminal_available: true,
                location: Some(corvid_protocol::wire::ViewSelection {
                    workspace_id: workspace_id.to_string(),
                    tab_id: tab_id.to_string(),
                    pane_id: pane_id.to_string(),
                }),
                ..Default::default()
            }],
            clients: Vec::new(),
            attention: Vec::new(),
            sequence: 0,
        };

        let snapshot = inventory_to_hub_snapshot(host_id, epoch, &inventory);
        assert_eq!(snapshot.epoch, epoch);
        assert_eq!(snapshot.agents.len(), 1);
        let record = snapshot.agents.values().next().unwrap();
        assert_eq!(record.provider_id.as_deref(), Some("aider"));
        assert_eq!(record.pending_requests, 1);
    }
}
