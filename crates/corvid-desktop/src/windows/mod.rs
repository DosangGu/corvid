use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::{Context, Result};
use corvid_async::{oneshot, watch};
use corvid_client::view_state::ViewStore;
use corvid_client::view_state::windows::{WindowRegistry, WindowState};
use corvid_extension_host::{
    DEFAULT_GRACEFUL_STOP_TIMEOUT, ExtensionHostSettings, retire_and_shutdown,
};
use gpui::{
    App, AppContext, Bounds, Entity, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowHandle, WindowId, WindowOptions, px, size,
};
use uuid::Uuid;

use crate::plugin_host::PluginServices;
use crate::terminal::session::Destination;
use crate::workspace::{Lifetime, WorkspaceView};

mod focus;
pub(crate) mod plugins;
pub(crate) mod settings;
mod storage;
pub(crate) mod update;
mod update_sync;

use storage::{
    WindowStorage, daemon_startup_env, plan_new_window, plan_reclaimed_window, plan_restored_window,
};

pub struct WindowLaunch {
    pub lifetime: Lifetime,
    pub store: ViewStore,
    pub destination: Option<Destination>,
    pub picker: bool,
}

pub(crate) struct Entry {
    pub(crate) state: Option<WindowState>,
    pub(crate) lifetime: Lifetime,
    pub(crate) handle: WindowHandle<WorkspaceView>,
    pub(crate) view: WeakEntity<WorkspaceView>,
}

#[derive(Clone)]
pub(crate) struct WorkspaceOrigin {
    pub(crate) view: WeakEntity<WorkspaceView>,
    pub(crate) window: WindowHandle<WorkspaceView>,
}

#[derive(Clone)]
pub struct DesktopWindows(pub(crate) Rc<Inner>);

pub(crate) struct Inner {
    storage: WindowStorage,
    pub(super) opening: Cell<usize>,
    pub(crate) settings: ExtensionHostSettings,
    pub(crate) entries: RefCell<HashMap<Uuid, Entry>>,
    pub(super) quitting: Cell<bool>,
    pub(super) applying: Cell<bool>,
    pub(super) failed_replacement: RefCell<Option<std::path::PathBuf>>,
    pub(super) ready_to_quit: Cell<bool>,
    pub(super) closing: RefCell<Vec<watch::Receiver<()>>>,
    pub(crate) plugins: RefCell<Option<PluginServices>>,
    pub(super) last_action_window: Cell<Option<WindowId>>,
    update: RefCell<Option<Entity<crate::windows::update::DesktopUpdate>>>,
    plugins_window: RefCell<Option<WindowHandle<crate::windows::plugins::PluginsView>>>,
    settings_window: RefCell<Option<WindowHandle<crate::windows::settings::SettingsView>>>,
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
            update: RefCell::new(None),
            plugins_window: RefCell::new(None),
            settings_window: RefCell::new(None),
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
        let handle = cx.open_window(options, move |window, cx| {
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::platform::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Plugins icon: {error}");
            }
            cx.new(|cx| crate::windows::plugins::PluginsView::new(windows, origin, window, cx))
        })?;
        *self.0.plugins_window.borrow_mut() = Some(handle);
        Ok(())
    }

    pub(crate) fn open_settings(
        &self,
        page: crate::windows::settings::SettingsPage,
        origin: WorkspaceOrigin,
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
        let handle = cx.open_window(options, move |window, cx| {
            #[cfg(target_os = "linux")]
            if let Err(error) = crate::platform::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Settings icon: {error}");
            }
            cx.new(|cx| {
                crate::windows::settings::SettingsView::new(
                    page, windows, update, origin, window, cx,
                )
            })
        })?;
        *self.0.settings_window.borrow_mut() = Some(handle);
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
                Some(&format!("{error:#}")),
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
            app_id: Some(crate::platform::app_icon::APP_ID.into()),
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
            if let Err(error) = crate::platform::app_icon::set_window_icons() {
                eprintln!("Could not set Corvid Desktop icon: {error}");
            }
            let closing = manager.clone();
            window.on_window_should_close(cx, move |_, cx| closing.close(id, cx));
            cx.new(|cx| WorkspaceView::new(launch, manager, window, cx))
        })?;
        let view = handle.update(cx, |_, _, cx| cx.entity().downgrade())?;
        self.0.entries.borrow_mut().insert(
            id,
            Entry {
                state: Some(state),
                lifetime,
                handle,
                view,
            },
        );
        Ok(())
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
        if self
            .0
            .plugins_window
            .borrow()
            .is_some_and(|h| h.window_id() == handle.window_id())
        {
            *self.0.plugins_window.borrow_mut() = None;
            window.remove_window();
            return;
        }
        if self
            .0
            .settings_window
            .borrow()
            .is_some_and(|h| h.window_id() == handle.window_id())
        {
            *self.0.settings_window.borrow_mut() = None;
            window.remove_window();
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
            && self.close(id, cx)
        {
            window.remove_window();
        }
    }

    pub fn start_shutdown(&self) -> Vec<watch::Receiver<()>> {
        self.0.quitting.set(true);
        let mut pending = Vec::new();
        if let Some(mut services) = self.0.plugins.borrow_mut().take() {
            services.supervisor_stop.take();
            services.hub_stop.take();
            services.extension_stop.take();
            let (done_tx, done_rx) = watch::channel(());
            let extension_handle = services.extension_handle;
            let supervisor = services.supervisor;
            if std::thread::Builder::new()
                .name("corvid-plugin-shutdown".into())
                .spawn(move || {
                    retire_and_shutdown(
                        &extension_handle,
                        &supervisor,
                        DEFAULT_GRACEFUL_STOP_TIMEOUT,
                    );
                    let _ = done_tx.send(());
                })
                .is_ok()
            {
                pending.push(done_rx);
            }
        }
        pending.extend(self.0.closing.borrow().clone());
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
