use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context, Result};
use corvid_async::{oneshot, watch};
use corvid_client::view_state::ViewStore;
use corvid_client::view_state::windows::{WindowRegistry, WindowState};
use corvid_extension_host::{DEFAULT_GRACEFUL_STOP_TIMEOUT, retire_and_shutdown};
use gpui::{
    App, AppContext, Bounds, Entity, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowHandle, WindowId, WindowOptions, px, size,
};
use uuid::Uuid;

use crate::host_registry::{DesktopHostRegistry, HostRouter, RegistryEffects, TrackedHostSummary};
use crate::plugin_host::PluginServices;
use crate::terminal::session::{Destination, Inventory};
use crate::workspace::{Lifetime, WorkspaceView};

mod focus;
pub(crate) mod placement;
pub(crate) mod plugins;
pub(crate) mod settings;
mod storage;
pub(crate) mod update;
mod update_sync;

use placement::{InitialPlacement, SavedRect, SavedWindowPlacement};
use storage::{
    WindowStorage, daemon_startup_env, load_initial_placement, load_last_placement,
    plan_new_window, plan_reclaimed_window, plan_restored_window,
};

pub struct WindowLaunch {
    pub id: Uuid,
    pub lifetime: Lifetime,
    pub store: ViewStore,
    pub destination: Option<Destination>,
    pub picker: bool,
}

pub(crate) struct Entry {
    pub(crate) state: Option<WindowState>,
    pub(crate) window_dir: PathBuf,
    pub(crate) lifetime: Lifetime,
    pub(crate) handle: WindowHandle<WorkspaceView>,
    pub(crate) view: WeakEntity<WorkspaceView>,
    pub(crate) last_placement: Option<SavedWindowPlacement>,
    pub(crate) last_saved_placement: Option<SavedWindowPlacement>,
    pub(crate) placement_save_task: Option<gpui::Task<()>>,
}

#[derive(Clone)]
pub(crate) struct WorkspaceOrigin {
    pub(crate) view: WeakEntity<WorkspaceView>,
    pub(crate) window: WindowHandle<WorkspaceView>,
}

enum PendingWindowOpen<T> {
    InFlight,
    Updated(T),
}

type SettingsOpenTarget = (
    crate::windows::settings::SettingsPage,
    Option<WorkspaceOrigin>,
);

fn begin_or_update_open<T>(slot: &RefCell<Option<PendingWindowOpen<T>>>, value: T) -> bool {
    let mut state = slot.borrow_mut();
    if state.is_some() {
        *state = Some(PendingWindowOpen::Updated(value));
        return false;
    }
    *state = Some(PendingWindowOpen::InFlight);
    true
}

fn finish_open<T>(slot: &RefCell<Option<PendingWindowOpen<T>>>) -> Option<T> {
    match slot.borrow_mut().take() {
        Some(PendingWindowOpen::Updated(value)) => Some(value),
        Some(PendingWindowOpen::InFlight) | None => None,
    }
}

pub(crate) type PluginShutdownSlot = std::sync::Arc<
    std::sync::Mutex<
        Option<(
            corvid_extension_host::ExtensionServerHandle,
            std::sync::Arc<std::sync::Mutex<corvid_extension_host::PluginSupervisor>>,
        )>,
    >,
>;

pub(crate) const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) fn shutdown_plugins_from_slot(slot: &PluginShutdownSlot) {
    let taken = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some((extension_handle, supervisor)) = taken {
        retire_and_shutdown(
            &extension_handle,
            &supervisor,
            DEFAULT_GRACEFUL_STOP_TIMEOUT,
        );
    }
}

#[derive(Clone)]
pub struct DesktopWindows(pub(crate) Rc<Inner>);

pub(crate) struct Inner {
    storage: WindowStorage,
    pub(super) opening: Cell<usize>,
    pub(crate) state_dir: PathBuf,
    pub(crate) entries: RefCell<HashMap<Uuid, Entry>>,
    pub(super) quitting: Cell<bool>,
    pub(super) applying: Cell<bool>,
    pub(super) failed_replacement: RefCell<Option<std::path::PathBuf>>,
    pub(super) ready_to_quit: Cell<bool>,
    pub(super) closing: RefCell<Vec<watch::Receiver<()>>>,
    pub(crate) plugins: RefCell<Option<PluginServices>>,
    pub(crate) plugin_snapshot: RefCell<Option<crate::plugin_host::PluginSnapshot>>,
    pub(crate) plugin_error: RefCell<Option<String>>,
    pub(crate) plugin_shutdown: PluginShutdownSlot,
    pub(crate) plugin_pane_views:
        RefCell<HashMap<Uuid, WeakEntity<crate::workspace::plugin_pane::PluginPaneView>>>,
    pub(crate) host_router: HostRouter,
    pub(crate) host_registry: RefCell<DesktopHostRegistry>,
    notifications: RefCell<Option<crate::platform::notifications::NotificationService>>,
    window_terminal_runs: RefCell<HashMap<WindowId, (Uuid, Uuid, Uuid)>>,
    pub(super) last_action_window: Cell<Option<WindowId>>,
    last_placement_window: Cell<Option<Uuid>>,
    update: RefCell<Option<Entity<crate::windows::update::DesktopUpdate>>>,
    pub(crate) plugins_window: RefCell<Option<WindowHandle<crate::windows::plugins::PluginsView>>>,
    plugins_opening: RefCell<Option<PendingWindowOpen<Option<WorkspaceOrigin>>>>,
    settings_window: RefCell<Option<WindowHandle<crate::windows::settings::SettingsView>>>,
    settings_opening: RefCell<Option<PendingWindowOpen<SettingsOpenTarget>>>,
}

struct OpeningGuard(DesktopWindows);

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        self.0.0.opening.set(self.0.0.opening.get() - 1);
    }
}

impl DesktopWindows {
    pub(crate) fn state_dir(&self) -> &std::path::Path {
        &self.0.state_dir
    }

    pub fn new(state_dir: PathBuf) -> Result<Self> {
        let storage = WindowStorage::start(WindowRegistry::new(state_dir.join("desktop-view")))?;
        let host_router = HostRouter::default();
        let host_registry = DesktopHostRegistry::new(host_router.clone());
        Ok(Self(Rc::new(Inner {
            storage,
            opening: Cell::new(0),
            state_dir,
            entries: RefCell::new(HashMap::new()),
            quitting: Cell::new(false),
            applying: Cell::new(false),
            failed_replacement: RefCell::default(),
            ready_to_quit: Cell::new(false),
            closing: RefCell::new(Vec::new()),
            plugins: RefCell::new(None),
            plugin_snapshot: RefCell::new(None),
            plugin_error: RefCell::new(None),
            plugin_shutdown: Default::default(),
            plugin_pane_views: RefCell::new(HashMap::new()),
            host_router,
            host_registry: RefCell::new(host_registry),
            notifications: RefCell::new(None),
            window_terminal_runs: RefCell::new(HashMap::new()),
            last_action_window: Cell::new(None),
            last_placement_window: Cell::new(None),
            update: RefCell::new(None),
            plugins_window: RefCell::new(None),
            plugins_opening: RefCell::new(None),
            settings_window: RefCell::new(None),
            settings_opening: RefCell::new(None),
        })))
    }

    pub(crate) fn open_plugins(&self, origin: Option<WorkspaceOrigin>, cx: &mut App) -> Result<()> {
        if let Some(handle) = *self.0.plugins_window.borrow()
            && handle
                .update(cx, |view, window, cx| {
                    view.set_origin(origin.clone(), cx);
                    window.activate_window();
                })
                .is_ok()
        {
            return Ok(());
        }
        if self.0.quitting.get() {
            return Ok(());
        }
        if !begin_or_update_open(&self.0.plugins_opening, origin.clone()) {
            return Ok(());
        }
        let options = WindowOptions {
            app_id: Some(crate::platform::app_icon::APP_ID.into()),
            titlebar: Some(TitlebarOptions {
                title: Some("Corvid Plugins".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(800.), px(600.)),
                cx,
            ))),
            window_min_size: Some(size(px(620.), px(440.))),
            ..Default::default()
        };
        let windows = self.clone();
        let open_task = cx.open_window(options, move |window, cx| {
            #[cfg(windows)]
            crate::platform::windows_hover::install(window);
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::platform::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Plugins icon: {error}");
            }
            let closing = windows.clone();
            window.on_window_should_close(cx, move |_, _| {
                *closing.0.plugins_window.borrow_mut() = None;
                true
            });
            cx.new(|cx| crate::windows::plugins::PluginsView::new(windows, origin, window, cx))
        });
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            cx.update(|cx| {
                let pending = finish_open(&windows.0.plugins_opening);
                match opened {
                    Ok(handle) => {
                        if windows.0.quitting.get() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                            return;
                        }
                        if let Some(latest_origin) = pending {
                            let _ = handle.update(cx, |view, window, cx| {
                                view.set_origin(latest_origin, cx);
                                window.activate_window();
                            });
                        }
                        *windows.0.plugins_window.borrow_mut() = Some(handle);
                    }
                    Err(error) => {
                        eprintln!("Could not open Corvid Plugins: {error:#}");
                    }
                }
            });
        })
        .detach();
        Ok(())
    }

    pub(crate) fn open_settings(
        &self,
        page: crate::windows::settings::SettingsPage,
        origin: Option<WorkspaceOrigin>,
        cx: &mut App,
    ) -> Result<()> {
        if let Some(handle) = *self.0.settings_window.borrow()
            && handle
                .update(cx, |view, window, cx| {
                    view.set_target(page, origin.clone(), cx);
                    window.activate_window();
                })
                .is_ok()
        {
            return Ok(());
        }
        if self.0.quitting.get() {
            return Ok(());
        }
        if !begin_or_update_open(&self.0.settings_opening, (page, origin.clone())) {
            return Ok(());
        }
        let options = WindowOptions {
            app_id: Some(crate::platform::app_icon::APP_ID.into()),
            titlebar: Some(TitlebarOptions {
                title: Some("Corvid Settings".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(760.), px(560.)),
                cx,
            ))),
            window_min_size: Some(size(px(600.), px(420.))),
            ..Default::default()
        };
        let windows = self.clone();
        let update = self.update_entity(cx);
        let open_task = cx.open_window(options, move |window, cx| {
            #[cfg(windows)]
            crate::platform::windows_hover::install(window);
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::platform::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Settings icon: {error}");
            }
            let closing = windows.clone();
            window.on_window_should_close(cx, move |_, _| {
                *closing.0.settings_window.borrow_mut() = None;
                true
            });
            cx.new(|cx| {
                crate::windows::settings::SettingsView::new(
                    page, windows, update, origin, window, cx,
                )
            })
        });
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let opened = open_task.await;
            cx.update(|cx| {
                let pending = finish_open(&windows.0.settings_opening);
                match opened {
                    Ok(handle) => {
                        if windows.0.quitting.get() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                            return;
                        }
                        if let Some((latest_page, latest_origin)) = pending {
                            let _ = handle.update(cx, |view, window, cx| {
                                view.set_target(latest_page, latest_origin, cx);
                                window.activate_window();
                            });
                        }
                        *windows.0.settings_window.borrow_mut() = Some(handle);
                    }
                    Err(error) => {
                        eprintln!("Could not open Corvid Settings: {error:#}");
                    }
                }
            });
        })
        .detach();
        Ok(())
    }

    pub(crate) fn update_entity(
        &self,
        cx: &mut App,
    ) -> Entity<crate::windows::update::DesktopUpdate> {
        if let Some(entity) = self.0.update.borrow().as_ref() {
            return entity.clone();
        }
        let windows = self.clone();
        let entity = cx.new(|_| crate::windows::update::DesktopUpdate::new(windows));
        *self.0.update.borrow_mut() = Some(entity.clone());
        entity
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn focus_or_open_settings(
        &self,
        default_page: crate::windows::settings::SettingsPage,
        origin: Option<WorkspaceOrigin>,
        cx: &mut App,
    ) -> Result<()> {
        if let Some(handle) = *self.0.settings_window.borrow()
            && handle
                .update(cx, |view, window, cx| {
                    view.set_target(view.page, origin.clone(), cx);
                    window.activate_window();
                })
                .is_ok()
        {
            return Ok(());
        }
        self.open_settings(default_page, origin, cx)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn check_for_updates(
        &self,
        origin: Option<WorkspaceOrigin>,
        cx: &mut App,
    ) -> Result<()> {
        self.open_settings(crate::windows::settings::SettingsPage::About, origin, cx)?;
        let update = self.update_entity(cx);
        update.update(cx, |view, cx| view.check_for_updates(cx));
        Ok(())
    }

    pub(crate) fn set_theme(
        &self,
        theme: crate::config::appearance::UiTheme,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Err(error) = cx
            .global_mut::<crate::config::appearance::Appearance>()
            .set_theme(theme)
        {
            drop(window.prompt(
                gpui::PromptLevel::Warning,
                "Could not save the color theme",
                Some(&crate::error_format::format_desktop_error(&error)),
                &["OK"],
                cx,
            ));
            return;
        }
        let colors = theme.palette().terminal_colors();
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        for handle in handles {
            let _ = handle.update(cx, |view, _, _| {
                view.apply_terminal_colors(colors.clone());
            });
        }
        cx.refresh_windows();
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
                        let placement = load_initial_placement(registry, &state, false);
                        Ok((state, dest, picker, placement))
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
                let placement = load_initial_placement(registry, &state, true);
                return Ok(vec![(state, Some(destination), false, placement)]);
            }
            if states.is_empty() {
                let state = registry.create()?;
                let (dest, picker) = plan_new_window(daemon_env);
                let placement = load_initial_placement(registry, &state, true);
                return Ok(vec![(state, dest, picker, placement)]);
            }
            let allow_last_fallback = states.len() == 1;
            Ok(states
                .into_iter()
                .map(|state| {
                    let (dest, picker) = plan_restored_window(
                        state.first_launch,
                        state.store.last().is_some(),
                        daemon_env,
                    );
                    let placement = load_initial_placement(registry, &state, allow_last_fallback);
                    (state, dest, picker, placement)
                })
                .collect())
        });
        let windows = self.clone();
        self.complete_open(restored, cx, move |states, mut cx| async move {
            let result = match states {
                Ok(states) => {
                    let mut open_result = Ok(());
                    for (state, destination, picker, placement) in states {
                        if windows.0.quitting.get() {
                            break;
                        }
                        if let Err(error) = windows
                            .open(state, destination, picker, placement, &mut cx)
                            .await
                        {
                            open_result = Err(error);
                            break;
                        }
                    }
                    open_result.and_then(|()| {
                        if windows.0.quitting.get() {
                            return Ok(());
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
                    })
                }
                Err(error) => Err(error),
            };
            if result.is_ok() && !windows.0.quitting.get() {
                cx.update(|cx| {
                    if windows.0.plugins.borrow().is_none() {
                        let _ = windows.start_plugin_services(cx);
                    }
                    windows.probe_running_local_daemon(cx);
                });
            }
            if let Err(error) = result
                && !windows.0.quitting.get()
            {
                eprintln!("Could not restore Desktop windows: {error:#}");
                cx.update(|cx| windows.quit(cx));
            }
        });
    }

    pub fn new_window(&self, cx: &mut App, failed: impl FnOnce(anyhow::Error, &mut App) + 'static) {
        if self.0.quitting.get() {
            return;
        }
        let (destination, picker) = plan_new_window(daemon_startup_env());
        let created = self.0.storage.request(|registry| {
            let state = registry.create()?;
            let last_placement = load_last_placement(registry);
            Ok((state, last_placement))
        });
        let windows = self.clone();
        self.complete_open(created, cx, move |state, mut cx| async move {
            let result = match state {
                Ok((state, last_placement)) => {
                    let placement =
                        cx.update(|cx| windows.new_window_placement(last_placement, cx));
                    windows
                        .open(state, destination, picker, placement, &mut cx)
                        .await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result
                && !windows.0.quitting.get()
            {
                cx.update(|cx| failed(error, cx));
            }
        });
    }

    pub(super) fn complete_open<T, F, Fut>(
        &self,
        request: Result<oneshot::Receiver<Result<T>>>,
        cx: &mut App,
        complete: F,
    ) where
        T: 'static,
        F: FnOnce(Result<T>, gpui::AsyncApp) -> Fut + 'static,
        Fut: std::future::Future<Output = ()> + 'static,
    {
        self.0.opening.set(self.0.opening.get() + 1);
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let _guard = OpeningGuard(windows.clone());
            let result = match request {
                Ok(request) => request
                    .await
                    .context("Desktop window storage stopped")
                    .and_then(|result| result),
                Err(error) => Err(error),
            };
            if !windows.0.quitting.get() {
                complete(result, cx.clone()).await;
            }
        })
        .detach();
    }

    pub(super) async fn open(
        &self,
        state: WindowState,
        destination: Option<Destination>,
        picker: bool,
        initial_placement: InitialPlacement,
        cx: &mut gpui::AsyncApp,
    ) -> Result<()> {
        if self.0.quitting.get() {
            return Ok(());
        }
        let id = state.id;
        let window_dir = state.directory().to_path_buf();
        let persisted_baseline = match &initial_placement {
            InitialPlacement::Exact {
                placement,
                from_window_file: true,
            } => Some(placement.clone()),
            InitialPlacement::Exact {
                from_window_file: false,
                ..
            }
            | InitialPlacement::NewWindowFrom(_)
            | InitialPlacement::Default => None,
        };
        let lifetime = Lifetime::default();
        let launch = WindowLaunch {
            id,
            lifetime: lifetime.clone(),
            store: state.store.clone(),
            destination,
            picker,
        };
        let open_task = cx.update(|cx| {
            let existing_windows = self.existing_window_bounds(cx);
            let (display_id, window_bounds) =
                placement::resolve_for_app(initial_placement, &existing_windows, cx);
            let options = WindowOptions {
                app_id: Some(crate::platform::app_icon::APP_ID.into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Corvid Desktop".into()),
                    appears_transparent: cfg!(any(windows, target_os = "macos")),
                    traffic_light_position: cfg!(target_os = "macos")
                        .then(|| gpui::point(px(12.), px(13.))),
                }),
                display_id,
                window_bounds: Some(window_bounds),
                window_min_size: Some(placement::min_window_size()),
                ..Default::default()
            };
            let manager = self.clone();
            cx.open_window(options, move |window, cx| {
                #[cfg(windows)]
                crate::platform::windows_hover::install(window);
                #[cfg(target_os = "linux")]
                if let Err(error) = crate::platform::app_icon::set_window_icons() {
                    eprintln!("Could not set Corvid Desktop icon: {error}");
                }
                let closing = manager.clone();
                window.on_window_should_close(cx, move |window, cx| closing.close(id, window, cx));
                cx.new(|cx| WorkspaceView::new(launch, manager, window, cx))
            })
        });
        let handle = open_task.await?;
        cx.update(|cx| {
            if self.0.quitting.get() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return Ok(());
            }
            let view = handle.update(cx, |_, _, cx| cx.entity().downgrade())?;
            let captured = handle
                .update(cx, |_, window, cx| {
                    SavedWindowPlacement::capture(window, cx)
                })
                .ok()
                .flatten();
            self.0.entries.borrow_mut().insert(
                id,
                Entry {
                    state: Some(state),
                    window_dir,
                    lifetime,
                    handle,
                    view,
                    last_placement: captured,
                    last_saved_placement: persisted_baseline,
                    placement_save_task: None,
                },
            );
            self.0.last_placement_window.set(Some(id));
            let _ = handle.update(cx, |_, _, cx| cx.notify());
            Ok(())
        })
    }

    pub(crate) fn record_window_bounds(&self, id: Uuid, window: &Window, cx: &mut App) {
        if self.0.quitting.get() {
            return;
        }
        let Some(captured) = SavedWindowPlacement::capture(window, cx) else {
            return;
        };
        self.0.last_placement_window.set(Some(id));
        let mut entries = self.0.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&id) else {
            return;
        };
        entry.last_placement = Some(captured.clone());
        if entry
            .last_saved_placement
            .as_ref()
            .is_some_and(|saved| saved.approx_eq(&captured))
        {
            entry.placement_save_task = None;
            return;
        }
        let windows = self.clone();
        entry.placement_save_task = Some(cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(placement::SAVE_DEBOUNCE)
                .await;
            cx.update(|_| windows.commit_debounced_placement(id));
        }));
    }

    fn commit_debounced_placement(&self, id: Uuid) {
        if self.0.quitting.get() {
            return;
        }
        let to_save = {
            let mut entries = self.0.entries.borrow_mut();
            let Some(entry) = entries.get_mut(&id) else {
                return;
            };
            entry.placement_save_task = None;
            let Some(latest) = entry.last_placement.clone() else {
                return;
            };
            if entry
                .last_saved_placement
                .as_ref()
                .is_some_and(|saved| saved.approx_eq(&latest))
            {
                return;
            }
            entry.last_saved_placement = Some(latest.clone());
            (entry.window_dir.clone(), latest)
        };
        self.0.storage.save_placement(to_save.0, to_save.1, true);
    }

    pub(super) fn new_window_placement(
        &self,
        last_from_disk: Option<SavedWindowPlacement>,
        cx: &mut App,
    ) -> InitialPlacement {
        let has_open_windows = !self.0.entries.borrow().is_empty();
        if !has_open_windows {
            return match last_from_disk {
                Some(placement) => InitialPlacement::Exact {
                    placement,
                    from_window_file: false,
                },
                None => InitialPlacement::Default,
            };
        }
        let base = self.active_window_live_placement(cx).or(last_from_disk);
        match base {
            Some(saved) => InitialPlacement::NewWindowFrom(saved),
            None => InitialPlacement::Default,
        }
    }

    fn active_window_live_placement(&self, cx: &mut App) -> Option<SavedWindowPlacement> {
        let active_id = cx.active_window().map(|window| window.window_id());
        let candidates: Vec<(WindowHandle<WorkspaceView>, Option<SavedWindowPlacement>)> = {
            let entries = self.0.entries.borrow();
            let mut ordered = Vec::with_capacity(entries.len());
            if let Some(active_id) = active_id
                && let Some(entry) = entries
                    .values()
                    .find(|entry| entry.handle.window_id() == active_id)
            {
                ordered.push((entry.handle, entry.last_placement.clone()));
            }
            if let Some(last_id) = self.0.last_placement_window.get()
                && let Some(entry) = entries.get(&last_id)
            {
                ordered.push((entry.handle, entry.last_placement.clone()));
            }
            for entry in entries.values() {
                ordered.push((entry.handle, entry.last_placement.clone()));
            }
            ordered
        };
        for (handle, cached) in candidates {
            let live = handle
                .update(cx, |_, window, cx| {
                    SavedWindowPlacement::capture(window, cx)
                })
                .ok()
                .flatten();
            if live.is_some() {
                return live;
            }
            if cached.is_some() {
                return cached;
            }
        }
        None
    }

    fn existing_window_bounds(&self, cx: &mut App) -> Vec<(Option<gpui::DisplayId>, SavedRect)> {
        let snapshots: Vec<(WindowHandle<WorkspaceView>, Option<SavedWindowPlacement>)> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| (entry.handle, entry.last_placement.clone()))
            .collect();
        snapshots
            .into_iter()
            .filter_map(|(handle, cached)| {
                let live = handle
                    .update(cx, |_, window, cx| {
                        let rect = SavedRect::from_gpui(window.inner_window_bounds().get_bounds());
                        rect.is_valid_window_bounds()
                            .then(|| (window.display(cx).map(|display| display.id()), rect))
                    })
                    .ok()
                    .flatten();
                live.or_else(|| {
                    cached.map(|placement| {
                        let display_id = placement.display_uuid.and_then(|uuid| {
                            cx.displays()
                                .into_iter()
                                .find(|display| display.uuid().ok() == Some(uuid))
                                .map(|display| display.id())
                        });
                        (display_id, placement.bounds)
                    })
                })
            })
            .collect()
    }

    pub(super) fn snapshot_live_placements(&self, cx: &mut App) {
        let active_window_id = cx.active_window().map(|window| window.window_id());
        let handles: Vec<(Uuid, WindowHandle<WorkspaceView>)> = self
            .0
            .entries
            .borrow()
            .iter()
            .map(|(&id, entry)| (id, entry.handle))
            .collect();
        for (id, handle) in handles {
            if active_window_id == Some(handle.window_id()) {
                self.0.last_placement_window.set(Some(id));
            }
            if let Ok(Some(captured)) = handle.update(cx, |_, window, cx| {
                SavedWindowPlacement::capture(window, cx)
            }) && let Some(entry) = self.0.entries.borrow_mut().get_mut(&id)
            {
                entry.last_placement = Some(captured);
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn active_workspace_origin(&self, cx: &App) -> Option<WorkspaceOrigin> {
        let active_id = cx.active_window().map(|window| window.window_id());
        if let Some(active_id) = active_id {
            let entry = self
                .0
                .entries
                .borrow()
                .values()
                .find(|entry| {
                    entry.handle.window_id() == active_id && entry.view.upgrade().is_some()
                })
                .map(|entry| WorkspaceOrigin {
                    view: entry.view.clone(),
                    window: entry.handle,
                });
            if entry.is_some() {
                return entry;
            }
        }
        self.fallback_workspace_origin()
    }

    pub(crate) fn fallback_workspace_origin(&self) -> Option<WorkspaceOrigin> {
        self.0
            .entries
            .borrow()
            .values()
            .find(|entry| entry.view.upgrade().is_some())
            .map(|entry| WorkspaceOrigin {
                view: entry.view.clone(),
                window: entry.handle,
            })
    }

    fn close(&self, id: Uuid, window: &Window, cx: &mut App) -> bool {
        if self.0.quitting.get() {
            return self.0.ready_to_quit.get();
        }
        let captured = SavedWindowPlacement::capture(window, cx);
        if !cfg!(target_os = "macos") && self.0.entries.borrow().len() == 1 {
            if let Some(placement) = captured
                && let Some(entry) = self.0.entries.borrow_mut().get_mut(&id)
            {
                entry.last_placement = Some(placement);
                self.0.last_placement_window.set(Some(id));
            }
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
        entry.placement_save_task = None;
        let last_placement = captured.or_else(|| entry.last_placement.take());
        self.clear_window_active_host(entry.handle.window_id());
        let storage = self.0.storage.clone();
        let state = entry.state.take();
        let closing = entry.lifetime.start_shutdown(move || {
            if let Some(state) = state
                && let Err(error) = storage.close(state, last_placement)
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
        if self.0.quitting.get() {
            return;
        }
        self.snapshot_live_placements(cx);
        if self.0.quitting.replace(true) {
            return;
        }
        if let Some(handle) = self.0.plugins_window.borrow_mut().take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        if let Some(handle) = self.0.settings_window.borrow_mut().take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        let pending = self.start_shutdown();
        let windows = self.clone();
        let timer = cx.background_executor().timer(SHUTDOWN_TIMEOUT);
        cx.spawn(async move |cx| {
            if !wait_for_shutdown_or_timeout(pending, timer).await {
                eprintln!(
                    "Corvid Desktop shutdown timed out after {SHUTDOWN_TIMEOUT:?}; quitting anyway"
                );
            }
            cx.update(|cx| windows.quit_after_shutdown(cx));
        })
        .detach();
    }

    fn quit_after_shutdown(&self, cx: &App) {
        self.0.ready_to_quit.set(true);
        cx.quit();
    }

    pub(crate) fn close_auxiliary_window(
        &self,
        window: &mut Window,
        origin: Option<WorkspaceOrigin>,
        cx: &mut App,
    ) {
        let id = window.window_handle().window_id();
        {
            let mut slot = self.0.plugins_window.borrow_mut();
            if slot.is_some_and(|h| h.window_id() == id) {
                *slot = None;
            }
        }
        {
            let mut slot = self.0.settings_window.borrow_mut();
            if slot.is_some_and(|h| h.window_id() == id) {
                *slot = None;
            }
        }
        window.remove_window();
        if !self.0.quitting.get()
            && let Some(origin) = origin
        {
            cx.defer(move |cx| {
                let _ = origin.window.update(cx, |view, window, cx| {
                    window.activate_window();
                    view.restore_focus_if_idle(window, cx);
                });
            });
        }
    }

    pub fn close_window(&self, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        if self
            .0
            .plugins_window
            .borrow()
            .is_some_and(|h| h.window_id() == handle.window_id())
            || self
                .0
                .settings_window
                .borrow()
                .is_some_and(|h| h.window_id() == handle.window_id())
        {
            self.close_auxiliary_window(window, self.fallback_workspace_origin(), cx);
            return;
        }
        let id = self
            .0
            .entries
            .borrow()
            .iter()
            .find(|(_, entry)| entry.handle.window_id() == handle.window_id())
            .map(|(id, _)| *id);
        if let Some(id) = id
            && self.close(id, window, cx)
        {
            window.remove_window();
        }
    }

    pub fn start_notifications(&self, cx: &mut App) {
        if self.0.notifications.borrow().is_some() {
            return;
        }
        let (service, events) =
            crate::platform::notifications::NotificationService::start(&self.0.state_dir);
        *self.0.notifications.borrow_mut() = Some(service);
        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Ok(event) = events.recv().await {
                cx.update(|cx| windows.handle_notification_event(event, cx));
            }
        })
        .detach();
    }

    fn handle_notification_event(
        &self,
        event: crate::platform::notifications::NotificationEvent,
        cx: &mut App,
    ) {
        use crate::platform::notifications::{ActivationTarget, NotificationEvent};

        match event {
            NotificationEvent::Activated(ActivationTarget::Terminal {
                host_id,
                remote_epoch,
                terminal_id,
            }) => {
                cx.activate(true);
                self.route_plugin_focus(host_id, remote_epoch, terminal_id, None, cx);
            }
            NotificationEvent::Activated(ActivationTarget::Window { window_id }) => {
                cx.activate(true);
                self.activate_window_by_id(window_id, cx);
            }
            NotificationEvent::Activated(ActivationTarget::PluginAction {
                plugin_id,
                action_id,
            }) => {
                cx.activate(true);
                if let Err(error) = self.invoke_plugin_action_by_id(&plugin_id, &action_id, cx) {
                    eprintln!(
                        "Could not invoke plugin action '{action_id}' for '{plugin_id}': {error:#}"
                    );
                }
            }
            NotificationEvent::Activated(ActivationTarget::OpenSettings) => {
                cx.activate(true);
                let origin = self.fallback_workspace_origin();
                if let Err(error) = self.open_settings(
                    crate::windows::settings::SettingsPage::Notifications,
                    origin,
                    cx,
                ) {
                    eprintln!("Could not open Desktop notification settings: {error:#}");
                }
            }
            NotificationEvent::Closed(_) => {}
            NotificationEvent::CapabilitiesChanged(_) => {
                if let Some(handle) = *self.0.settings_window.borrow() {
                    let _ = handle.update(cx, |_, _, cx| cx.notify());
                }
            }
        }
    }

    pub(crate) fn window_entry_id(&self, window_id: WindowId) -> Option<Uuid> {
        self.0
            .entries
            .borrow()
            .iter()
            .find(|(_, entry)| entry.handle.window_id() == window_id)
            .map(|(id, _)| *id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_terminal_osc_notification(
        &self,
        scope_id: &str,
        osc_id: Option<&str>,
        title: &str,
        body: &str,
        target: crate::platform::notifications::ActivationTarget,
        window_active: bool,
    ) {
        if let Some(service) = self.0.notifications.borrow_mut().as_mut() {
            service.send_terminal_osc(
                scope_id,
                osc_id,
                title,
                body,
                target,
                window_active,
                crate::platform::notifications::now_ms(),
                std::time::Instant::now(),
            );
        }
    }

    pub(crate) fn dismiss_terminal_osc_notification(&self, scope_id: &str, osc_id: &str) {
        if let Some(service) = self.0.notifications.borrow_mut().as_mut() {
            service.dismiss_terminal_osc(scope_id, osc_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_plugin_notification(
        &self,
        plugin_id: &str,
        notification_id: Option<&str>,
        title: &str,
        body: &str,
        sound: bool,
        target: crate::platform::notifications::ActivationTarget,
        cx: &App,
    ) {
        let active_terminal = cx.active_window().and_then(|active_window| {
            self.0
                .window_terminal_runs
                .borrow()
                .get(&active_window.window_id())
                .copied()
        });
        if let Some(service) = self.0.notifications.borrow_mut().as_mut() {
            service.send_plugin_notification(
                plugin_id,
                notification_id,
                title,
                body,
                sound,
                target,
                active_terminal,
                crate::platform::notifications::now_ms(),
            );
        }
    }

    pub(crate) fn dismiss_plugin_notification(&self, plugin_id: &str, notification_id: &str) {
        if let Some(service) = self.0.notifications.borrow_mut().as_mut() {
            service.dismiss_plugin_notification(plugin_id, notification_id);
        }
    }

    pub(crate) fn set_window_terminal_run(
        &self,
        window_id: WindowId,
        current_terminal: Option<(Uuid, Uuid, Uuid)>,
    ) {
        let mut runs = self.0.window_terminal_runs.borrow_mut();
        if let Some(run) = current_terminal {
            runs.insert(window_id, run);
        } else {
            runs.remove(&window_id);
        }
    }

    pub(crate) fn clear_window_terminal_run(&self, window_id: WindowId) {
        self.0.window_terminal_runs.borrow_mut().remove(&window_id);
    }

    pub(crate) fn hydrate_hub_from_host_registry(&self) {
        let plugins_guard = self.0.plugins.borrow();
        let Some(services) = plugins_guard.as_ref() else {
            return;
        };
        self.0
            .host_registry
            .borrow()
            .core()
            .hydrate_hub(&services.hub_handle);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_active_host(
        &self,
        window_id: WindowId,
        destination: Destination,
        host_id: Uuid,
        epoch: Uuid,
        endpoint: corvid_client::ControlEndpoint,
        inventory: std::sync::Arc<Inventory>,
        cx: &mut App,
    ) {
        let effects = {
            let plugins_guard = self.0.plugins.borrow();
            let hub = plugins_guard.as_ref().map(|s| &s.hub_handle);
            self.0
                .host_registry
                .borrow_mut()
                .core_mut()
                .record_active_host(
                    window_id,
                    destination,
                    host_id,
                    epoch,
                    endpoint,
                    inventory,
                    std::time::Instant::now(),
                    hub,
                )
        };
        self.apply_registry_effects(effects, cx);
    }

    pub(crate) fn endpoint_for_host(
        &self,
        host_id: Uuid,
    ) -> Option<corvid_client::ControlEndpoint> {
        self.0.host_router.endpoint_for_host(host_id)
    }

    pub(crate) fn register_discovered_host(
        &self,
        destination: Destination,
        host_id: Uuid,
        epoch: Option<Uuid>,
        endpoint: corvid_client::ControlEndpoint,
        inventory: Option<std::sync::Arc<Inventory>>,
        cx: &mut App,
    ) {
        let effects = {
            let plugins_guard = self.0.plugins.borrow();
            let hub = plugins_guard.as_ref().map(|s| &s.hub_handle);
            self.0
                .host_registry
                .borrow_mut()
                .core_mut()
                .register_discovered_host(
                    destination,
                    host_id,
                    epoch,
                    endpoint,
                    inventory,
                    std::time::Instant::now(),
                    hub,
                )
        };
        self.apply_registry_effects(effects, cx);
    }

    pub(crate) fn clear_window_active_host(&self, window_id: WindowId) {
        self.clear_window_terminal_run(window_id);
        self.0
            .host_registry
            .borrow_mut()
            .core_mut()
            .clear_window_active_host(window_id);
    }

    pub(crate) fn reconnect_tracked_host(&self, destination: &Destination, cx: &App) {
        let cmd = self
            .0
            .host_registry
            .borrow()
            .core()
            .reconnect_host(destination);
        if let Some(cmd) = cmd {
            self.0
                .host_registry
                .borrow_mut()
                .apply_watch_commands(vec![cmd], cx);
        }
    }

    pub(crate) fn tracked_host(&self, destination: &Destination) -> Option<TrackedHostSummary> {
        self.0
            .host_registry
            .borrow()
            .core()
            .tracked_host(destination)
    }

    pub(crate) fn tracked_destinations(&self) -> Vec<Destination> {
        self.0.host_registry.borrow().core().tracked_destinations()
    }

    pub(crate) fn handle_host_watch_update(
        &self,
        destination: Destination,
        host_id: Uuid,
        update: crate::connection::snapshot_hub::SnapshotUpdate,
        cx: &mut App,
    ) {
        let is_ready = update.status == crate::connection::snapshot_hub::WatchStatus::Ready;
        let effects = {
            let plugins_guard = self.0.plugins.borrow();
            if is_ready && let Some(services) = plugins_guard.as_ref() {
                services.remote_service_events.notify_host_online(host_id);
            }
            let hub = plugins_guard.as_ref().map(|s| &s.hub_handle);
            self.0
                .host_registry
                .borrow_mut()
                .core_mut()
                .apply_watch_update(&destination, host_id, update, hub)
        };
        self.apply_registry_effects(effects, cx);
    }

    pub(crate) fn route_background_session_restore(
        &self,
        expected_host_id: Option<Uuid>,
        workspace_id: &str,
        pane_id: Option<&str>,
        mode: corvid_protocol::wire::SessionRestoreMode,
        cx: &mut App,
    ) {
        let Some((destination, host_id, view)) = self
            .0
            .host_registry
            .borrow()
            .core()
            .find_workspace_target(workspace_id, pane_id, expected_host_id)
        else {
            return;
        };
        let active = cx.active_window().map(|w| w.window_id());
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        let target = active
            .and_then(|id| handles.iter().copied().find(|h| h.window_id() == id))
            .or_else(|| handles.into_iter().next());
        if let Some(handle) = target {
            let pane_only = pane_id.is_some();
            let target = crate::terminal::session::AttachTarget::RestoreSessions {
                view,
                host_id,
                pane_only,
                automatic_epoch: None,
                mode: Some(mode),
            };
            let _ = handle.update(cx, |ws, window, cx| {
                ws.restore_background_sessions(destination, target, window, cx);
            });
        }
    }

    fn apply_registry_effects(&self, effects: RegistryEffects, cx: &mut App) {
        if !effects.watch_commands.is_empty() {
            let mut registry = self.0.host_registry.borrow_mut();
            registry.ensure_event_loop(self, cx);
            registry.apply_watch_commands(effects.watch_commands, cx);
        }
        if effects.ui_changed {
            self.notify_workspace_views(cx);
        }
    }

    pub(crate) fn notify_workspace_views(&self, cx: &mut App) {
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .values()
            .map(|entry| entry.handle)
            .collect();
        for handle in handles {
            let _ = handle.update(cx, |_, _, cx| cx.notify());
        }
    }

    pub(crate) fn probe_running_local_daemon(&self, cx: &mut App) {
        {
            let mut registry = self.0.host_registry.borrow_mut();
            if registry.local_probe_started
                || registry.core().is_tracked(&Destination::Local)
                || self.0.quitting.get()
            {
                return;
            }
            registry.local_probe_started = true;
        }
        let Ok(runtime) = corvid_client::runtime_path(None) else {
            return;
        };
        let (send, receive) = oneshot::channel();
        let Ok(_thread) = crate::connection::inventory_runtime::start(
            "corvid-desktop-local-probe",
            move || async move {
                let endpoint = corvid_client::ControlEndpoint::Local(runtime);
                let Ok(Ok(state)) = crate::connection::inventory_runtime::timeout(
                    std::time::Duration::from_secs(2),
                    endpoint.current_snapshot(None),
                )
                .await
                else {
                    return;
                };
                let Ok(host_id) = Uuid::parse_str(&state.session().host_id) else {
                    return;
                };
                let epoch = Uuid::parse_str(&state.session().server_epoch).ok();
                let inventory = std::sync::Arc::new(Inventory::read(&state));
                let _ = send.send((host_id, epoch, endpoint, inventory));
            },
        ) else {
            return;
        };
        let windows = self.clone();
        cx.spawn(async move |cx| {
            let Ok((host_id, epoch, endpoint, inventory)) = receive.await else {
                return;
            };
            cx.update(|cx| {
                if !windows.0.quitting.get()
                    && !windows
                        .0
                        .host_registry
                        .borrow()
                        .core()
                        .is_tracked(&Destination::Local)
                {
                    windows.register_discovered_host(
                        Destination::Local,
                        host_id,
                        epoch,
                        endpoint,
                        Some(inventory),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(crate) fn notification_capabilities(
        &self,
    ) -> crate::platform::notifications::NotificationCapabilities {
        self.0
            .notifications
            .borrow()
            .as_ref()
            .map_or_else(Default::default, |service| service.capabilities())
    }

    pub(crate) fn notification_settings(
        &self,
    ) -> crate::platform::notifications::NotificationSettings {
        self.0
            .notifications
            .borrow()
            .as_ref()
            .map_or_else(Default::default, |service| service.settings().clone())
    }

    pub(crate) fn update_notification_settings(
        &self,
        settings: crate::platform::notifications::NotificationSettings,
    ) -> Result<()> {
        if let Some(service) = self.0.notifications.borrow_mut().as_mut() {
            service.update_settings(settings)?;
        }
        Ok(())
    }

    pub(crate) fn send_test_notification(
        &self,
    ) -> std::result::Result<(), crate::platform::notifications::NotificationError> {
        let mut guard = self.0.notifications.borrow_mut();
        let service = guard
            .as_mut()
            .ok_or(crate::platform::notifications::NotificationError::Unavailable)?;
        service.send_test()
    }

    pub fn start_shutdown(&self) -> Vec<watch::Receiver<()>> {
        self.0.quitting.set(true);
        let mut pending = Vec::new();
        if let Some(mut notifications) = self.0.notifications.borrow_mut().take() {
            let (done_tx, done_rx) = watch::channel(());
            if std::thread::Builder::new()
                .name("corvid-notify-shutdown".into())
                .spawn(move || {
                    notifications.shutdown();
                    drop(notifications);
                    let _ = done_tx.send(());
                })
                .is_ok()
            {
                pending.push(done_rx);
            }
        }
        pending.extend(self.0.host_registry.borrow_mut().take_shutdown_watchers());
        if let Some(mut services) = self.0.plugins.borrow_mut().take() {
            services.remote_service_events.shutdown();
            services.supervisor_stop.take();
            let hub_stop = services.hub_stop.take();
            let extension_stop = services.extension_stop.take();
            let hub_thread = services.hub_thread.take();
            let extension_thread = services.extension_thread.take();
            let (done_tx, done_rx) = watch::channel(());
            let slot = std::sync::Arc::clone(&self.0.plugin_shutdown);
            if std::thread::Builder::new()
                .name("corvid-plugin-shutdown".into())
                .spawn(move || {
                    shutdown_plugins_from_slot(&slot);
                    drop(hub_stop);
                    drop(extension_stop);
                    if let Some(handle) = hub_thread {
                        let _ = handle.join();
                    }
                    if let Some(handle) = extension_thread {
                        let _ = handle.join();
                    }
                    let _ = done_tx.send(());
                })
                .is_ok()
            {
                pending.push(done_rx);
            }
        }
        pending.extend(self.0.closing.borrow().clone());
        let mut placement_entries = Vec::new();
        let mut last_placement = None;
        let preferred_last_id = self.0.last_placement_window.get();
        {
            let mut entries = self.0.entries.borrow_mut();
            for (&id, entry) in entries.iter_mut() {
                entry.placement_save_task = None;
                let Some(placement) = entry.last_placement.clone() else {
                    continue;
                };
                if preferred_last_id == Some(id) || last_placement.is_none() {
                    last_placement = Some(placement.clone());
                }
                let already_saved = entry
                    .last_saved_placement
                    .as_ref()
                    .is_some_and(|saved| saved.approx_eq(&placement));
                if !already_saved {
                    entry.last_saved_placement = Some(placement.clone());
                    placement_entries.push((entry.window_dir.clone(), placement));
                }
            }
        }
        if let Some(flushed) = self
            .0
            .storage
            .flush_placements(placement_entries, last_placement)
        {
            pending.push(flushed);
        }
        pending.extend(
            self.0
                .entries
                .borrow()
                .values()
                .map(|entry| entry.lifetime.start_shutdown(|| {})),
        );
        pending
    }
}

pub async fn wait_for_shutdown(pending: Vec<watch::Receiver<()>>) {
    for mut shutdown in pending {
        let _ = shutdown.changed().await;
    }
}

pub async fn wait_for_shutdown_or_timeout(
    pending: Vec<watch::Receiver<()>>,
    timer: impl std::future::Future<Output = ()>,
) -> bool {
    corvid_async::pin!(timer);
    let wait = wait_for_shutdown(pending);
    corvid_async::pin!(wait);
    corvid_async::select! {
        () = &mut wait => true,
        () = &mut timer => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_window_open_only_emits_followup_updates_when_retriggered() {
        let slot: RefCell<Option<PendingWindowOpen<&'static str>>> = RefCell::new(None);
        assert!(begin_or_update_open(&slot, "first"));
        assert_eq!(finish_open(&slot), None);

        assert!(begin_or_update_open(&slot, "first"));
        assert!(!begin_or_update_open(&slot, "second"));
        assert_eq!(finish_open(&slot), Some("second"));

        assert!(begin_or_update_open(&slot, "third"));
        assert_eq!(finish_open(&slot), None);
    }

    #[test]
    fn wait_for_shutdown_or_timeout_reports_completion_and_timeout() {
        corvid_async::task::block_on(async {
            let (tx, rx) = watch::channel(());
            drop(tx);
            let completed = wait_for_shutdown_or_timeout(
                vec![rx],
                corvid_async::time::sleep(std::time::Duration::from_secs(5)),
            )
            .await;
            assert!(completed);

            let (_stalled_tx, stalled_rx) = watch::channel(());
            let timed_out = wait_for_shutdown_or_timeout(
                vec![stalled_rx],
                corvid_async::time::sleep(std::time::Duration::from_millis(20)),
            )
            .await;
            assert!(!timed_out);
        })
        .unwrap();
    }
}
