mod actions;
mod chrome;
mod host_watch;
mod layout;
mod lifetime;
mod overlays;
mod plugin_focus;
pub(crate) mod plugin_pane;
mod plugins;
mod session;

use chrome::tab_bar;
use overlays::{naming, navigation, switcher, workspace_creation};

pub use lifetime::Lifetime;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(windows)]
use corvid_client::WslDistribution;
use corvid_client::view_state::{SavedView, ViewStore};
use corvid_client::{ControlEndpoint, SshAlias};
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::layout_node_state::Body as Node;
use corvid_protocol::wire::{CloseView, SplitAxis, TabState, ViewSelection, WorkspaceState};
use gpui::{
    App, AppContext, AsyncWindowContext, Context, Div, Entity, FocusHandle, IntoElement,
    KeyDownEvent, MouseButton, PromptButton, PromptLevel, SharedString, Stateful, Task, Window,
    WindowHandle, div, prelude::*, rgb,
};

use crate::config::appearance::{self, Appearance, ThemePalette, ui_px};
use crate::config::command_history::CommandHistory;
use crate::config::shortcuts;
use crate::connection::ssh_hosts;
use crate::terminal::session::{AttachTarget, Connection, Destination, Inventory, Session, Ui};
use crate::terminal::view::{PendingPanePointer, TerminalView, preview};
use crate::ui::widgets::{button, button_frame, pill_badge};
use crate::windows::{DesktopWindows, WindowLaunch};
use corvid_async::{oneshot, watch};

async fn watch_on_frames<T: Clone + 'static>(
    mut changes: watch::Receiver<T>,
    cx: &mut AsyncWindowContext,
    update: impl Fn(T, &mut Window, &mut App) -> bool + Clone + 'static,
) {
    while changes.changed().await.is_ok() {
        let (complete, frame) = oneshot::channel();
        let update = update.clone();
        cx.on_next_frame(move |window, cx| {
            if complete.is_closed() {
                return;
            }
            let latest = changes.borrow_and_update().clone();
            if update(latest, window, cx) {
                let _ = complete.send(changes);
            }
        });
        let Ok(receiver) = frame.await else {
            break;
        };
        changes = receiver;
    }
}

pub struct WorkspaceView {
    window_id: uuid::Uuid,
    windows: DesktopWindows,
    store: ViewStore,
    restore_picker_shown: bool,
    naming: Option<naming::NameDraft>,
    creation: Option<workspace_creation::Draft>,
    recent_folders: HashMap<String, Vec<String>>,
    lifetime: Lifetime,
    setup_focus: FocusHandle,
    hosts: std::io::Result<Vec<SshAlias>>,
    host_scan: Option<Task<()>>,
    #[cfg(windows)]
    distributions: anyhow::Result<Vec<WslDistribution>>,
    #[cfg(windows)]
    wsl_scan: Option<Task<()>>,
    host_switch: Option<Task<()>>,
    session: Option<Session>,
    destination: Option<Destination>,
    direct_sessions: HashMap<Destination, LiveDirectSession>,
    host_lookups: HashMap<Destination, Task<()>>,
    lookup_errors: HashMap<Destination, &'static str>,
    terminal: Option<Entity<TerminalView>>,
    plugin_panes: HashMap<String, Entity<plugin_pane::PluginPaneView>>,
    selected: Option<ViewSelection>,
    synced_ui: Option<Ui>,
    pending_pane_pointer: Option<(ViewSelection, PendingPanePointer)>,
    pane_hover: layout::PaneHoverState,
    clearing_snapshots: HashSet<uuid::Uuid>,
    tab_bar: tab_bar::TabBar,
    preferred_tabs: HashMap<String, String>,
    preferred_panes: HashMap<String, String>,
    updates: Option<Task<()>>,
    events: Option<Task<()>>,
    error: Option<String>,
    toast: Option<chrome::toast::WorkspaceToast>,
    toast_seq: u64,
    last_ui_message: Option<String>,
    switcher_open: bool,
    switcher: switcher::Picker,
    dismissed_legacy_hosts: std::collections::HashSet<String>,
    dismissed_restore_errors: std::collections::HashSet<chrome::banners::RestoreErrorKey>,
    terminal_window: WindowHandle<Self>,
    pub(crate) zoom_pane: bool,
    navigation: Option<navigation::Overlay>,
    leader: bool,
    menu_open: bool,
    menu_create: bool,
    menu_index: usize,
    pending_rename_tab: Option<(String, String)>,
    pending_preview_tab: Option<(String, String)>,
    pending_select: Option<(ViewSelection, bool)>,
    #[cfg(target_os = "macos")]
    last_window_title: Option<String>,
    _setup_focus_subscription: gpui::Subscription,
}

#[derive(Clone)]
struct LiveDirectSession {
    destination: Destination,
    session: Session,
}

impl WorkspaceView {
    pub fn new(
        launch: WindowLaunch,
        windows: DesktopWindows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let WindowLaunch {
            id,
            lifetime,
            store,
            destination,
            picker,
        } = launch;
        let destination = destination.or_else(|| {
            store
                .last()
                .and_then(|saved| Destination::from_saved(saved.target).ok())
        });
        let setup_focus = cx.focus_handle();
        window.focus(&setup_focus, cx);
        let setup_focus_subscription = cx.on_focus(&setup_focus, window, |view, window, cx| {
            if view.should_focus_terminal() {
                view.focus_terminal(window, cx);
            }
        });
        let mut view = Self {
            window_id: id,
            windows,
            store,
            restore_picker_shown: false,
            naming: None,
            creation: None,
            recent_folders: HashMap::new(),
            lifetime,
            setup_focus,
            hosts: Ok(Vec::new()),
            host_scan: None,
            #[cfg(windows)]
            distributions: Ok(Vec::new()),
            #[cfg(windows)]
            wsl_scan: None,
            host_switch: None,
            session: None,
            destination: None,
            direct_sessions: HashMap::new(),
            host_lookups: HashMap::new(),
            lookup_errors: HashMap::new(),
            terminal: None,
            plugin_panes: HashMap::new(),
            selected: None,
            synced_ui: None,
            pending_pane_pointer: None,
            pane_hover: layout::PaneHoverState::default(),
            clearing_snapshots: HashSet::new(),
            tab_bar: tab_bar::TabBar::default(),
            preferred_tabs: HashMap::new(),
            preferred_panes: HashMap::new(),
            updates: None,
            events: None,
            error: None,
            toast: None,
            toast_seq: 0,
            last_ui_message: None,
            switcher_open: false,
            switcher: switcher::Picker::default(),
            dismissed_legacy_hosts: std::collections::HashSet::new(),
            dismissed_restore_errors: std::collections::HashSet::new(),
            terminal_window: window.window_handle().downcast().expect("workspace window"),
            zoom_pane: false,
            navigation: None,
            leader: false,
            menu_open: false,
            menu_create: false,
            menu_index: 0,
            pending_rename_tab: None,
            pending_preview_tab: None,
            pending_select: None,
            #[cfg(target_os = "macos")]
            last_window_title: None,
            _setup_focus_subscription: setup_focus_subscription,
        };
        cx.on_release(|view, cx| {
            view.clear_plugin_panes(cx);
            if let Some(session) = &view.session {
                session.drop_all_images(None, cx);
            }
            for live in view.direct_sessions.values() {
                live.session.drop_all_images(None, cx);
            }
            view.lifetime.stop();
        })
        .detach();
        cx.observe_window_activation(window, |view, window, cx| {
            if window.is_window_active() && window.focused(cx).is_none() {
                view.restore_focus_if_idle(window, cx);
            }
        })
        .detach();
        cx.observe_window_bounds(window, |view, window, cx| {
            view.windows
                .record_window_bounds(view.window_id, window, cx);
        })
        .detach();
        if picker {
            view.show_switcher(window, cx);
        } else {
            let default_destination = if std::env::var_os("CORVID_RUNTIME_DIR").is_some() {
                Destination::Local
            } else {
                Destination::DirectLocal
            };
            view.switch_to(
                destination.unwrap_or(default_destination),
                AttachTarget::Default,
                window,
                cx,
            );
        }
        view
    }

    pub(crate) fn apply_terminal_colors(&self, colors: corvid_protocol::wire::TerminalColors) {
        if let Some(session) = &self.session {
            session.update_terminal_colors(colors.clone());
        }
        for live in self.direct_sessions.values() {
            live.session.update_terminal_colors(colors.clone());
        }
    }

    pub(crate) fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.host_switch = None;
        self.clear_plugin_panes(cx);
        for live in self.direct_sessions.values() {
            live.session.drop_all_images(Some(window), cx);
        }
        self.direct_sessions.clear();
        self.lifetime.resume();
        if let Some(destination) = self.destination.clone() {
            if destination.is_direct() {
                self.start_direct_session(destination, AttachTarget::Default, false, window, cx);
            } else {
                self.connect(destination, AttachTarget::Default, false, window, cx);
            }
        }
    }

    fn new_window(&mut self, cx: &mut Context<Self>) {
        let windows = self.windows.clone();
        let owner = cx.entity().downgrade();
        cx.defer(move |cx| {
            windows.new_window(cx, move |error, cx| {
                let _ = owner.update(cx, |view, cx| {
                    view.set_error(crate::error_format::format_desktop_error(&error), cx);
                });
            });
        });
    }

    pub(crate) fn session_ui(&self) -> Option<Ui> {
        self.session.as_ref().map(Session::ui)
    }

    pub(crate) fn current_ssh_alias(&self) -> Option<String> {
        match &self.destination {
            Some(Destination::Ssh(alias) | Destination::DirectSsh(alias)) => {
                Some(alias.as_str().to_owned())
            }
            _ => None,
        }
    }

    pub(crate) fn is_direct_mode(&self) -> bool {
        self.destination
            .as_ref()
            .is_some_and(Destination::is_direct)
            || self.session.as_ref().is_some_and(|s| s.ui().direct_mode)
    }

    pub(crate) fn current_daemon_endpoint(&self) -> Option<(ControlEndpoint, String)> {
        if self.is_direct_mode() {
            return None;
        }
        let ui = self.session.as_ref().map(Session::ui);
        let endpoint = ui
            .as_ref()
            .and_then(|ui| ui.endpoint.clone())
            .or_else(|| {
                let host_id = ui
                    .as_ref()
                    .and_then(|ui| ui.host_id.as_deref())
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())?;
                self.windows.endpoint_for_host(host_id)
            })
            .or_else(|| match self.destination.as_ref() {
                None | Some(Destination::Local) => corvid_client::runtime_path(None)
                    .ok()
                    .map(ControlEndpoint::Local),
                Some(Destination::Ssh(alias)) => SshAlias::new(alias.as_str().to_owned())
                    .ok()
                    .map(ControlEndpoint::Ssh),
                #[cfg(windows)]
                Some(Destination::Wsl(distro)) => Some(ControlEndpoint::Wsl(distro.clone())),
                _ => None,
            })?;
        let label = match &endpoint {
            ControlEndpoint::Local(_) => String::from("Local daemon"),
            ControlEndpoint::Ssh(alias) => format!("SSH ({})", alias.as_str()),
            #[cfg(windows)]
            ControlEndpoint::Wsl(distro) => format!("WSL ({})", distro.as_str()),
            #[cfg(not(windows))]
            ControlEndpoint::Wsl(_) => String::from("WSL daemon"),
        };
        Some((endpoint, label))
    }

    pub(crate) fn toggle_zoom(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_pane = !self.zoom_pane;
        cx.notify();
    }

    pub(super) fn open_settings(
        &mut self,
        page: crate::windows::settings::SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let windows = self.windows.clone();
        let origin = crate::windows::WorkspaceOrigin {
            view: cx.entity().downgrade(),
            window: self.terminal_window,
        };
        let owner = cx.entity().downgrade();
        cx.defer(move |cx| {
            if let Err(error) = windows.open_settings(page, Some(origin), cx) {
                let _ = owner.update(cx, |view, cx| {
                    view.set_error(
                        format!(
                            "Could not open settings window: {}",
                            crate::error_format::format_desktop_error(&error)
                        ),
                        cx,
                    );
                });
            }
        });
        cx.notify();
    }

    pub(super) fn open_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlay(window, cx);
        let windows = self.windows.clone();
        let origin = crate::windows::WorkspaceOrigin {
            view: cx.entity().downgrade(),
            window: self.terminal_window,
        };
        let owner = cx.entity().downgrade();
        cx.defer(move |cx| {
            if let Err(error) = windows.open_plugins(Some(origin), cx) {
                let _ = owner.update(cx, |view, cx| {
                    view.set_error(
                        format!(
                            "Could not open plugins window: {}",
                            crate::error_format::format_desktop_error(&error)
                        ),
                        cx,
                    );
                });
            }
        });
        cx.notify();
    }

    pub(crate) fn clear_plugin_panes(&mut self, cx: &mut App) {
        for (_, pane) in self.plugin_panes.drain() {
            pane.update(cx, |view, _| view.detach_and_cleanup());
        }
    }

    pub(crate) fn owns_plugin_pane(&self, instance_id: uuid::Uuid, cx: &App) -> bool {
        self.plugin_panes
            .values()
            .any(|pane| pane.read(cx).instance_id() == instance_id)
    }

    pub(crate) fn active_focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        if let Some(selected) = &self.selected
            && let Some(plugin_pane) = self.plugin_panes.get(&selected.pane_id)
        {
            return Some(plugin_pane.read(cx).focus_handle().clone());
        }
        self.terminal
            .as_ref()
            .map(|terminal| terminal.read(cx).focus_handle().clone())
    }

    pub(crate) fn has_active_pane_view(&self) -> bool {
        self.terminal.is_some()
            || self
                .selected
                .as_ref()
                .is_some_and(|sel| self.plugin_panes.contains_key(&sel.pane_id))
    }

    pub(crate) fn focus_terminal(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.active_focus_handle(cx) {
            window.focus(&focus, cx);
        }
    }

    pub(crate) fn restore_focus_if_idle(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher_open
            || self.menu_open
            || self.navigation.is_some()
            || self.creation.is_some()
            || self.naming.is_some()
        {
            return;
        }
        if self.has_active_pane_view() {
            self.focus_terminal(window, cx);
        } else {
            window.focus(&self.setup_focus, cx);
        }
    }

    pub(super) fn should_focus_terminal(&self) -> bool {
        should_focus_terminal_state(
            self.has_active_pane_view(),
            self.switcher_open,
            self.menu_open,
            self.navigation.is_some(),
            self.creation.is_some(),
            self.naming.is_some(),
            self.leader,
        )
    }

    pub(crate) fn active_terminal_run(&self) -> Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)> {
        let ui = self.session.as_ref()?.ui();
        if !ui.connected || ui.direct_mode {
            return None;
        }
        let host_id = uuid::Uuid::parse_str(ui.host_id.as_deref()?).ok()?;
        let epoch = uuid::Uuid::parse_str(ui.epoch.as_deref()?).ok()?;
        let terminal_id = uuid::Uuid::parse_str(ui.terminal_id.as_deref()?).ok()?;
        Some((host_id, epoch, terminal_id))
    }

    pub(super) fn transition_in_flight(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.is_changing() || session.ui().selected != self.selected)
    }

    pub(super) fn clear_stale_pending_preview(
        &mut self,
        ui: Option<&Ui>,
        transition_in_flight: bool,
    ) {
        let keep = self.pending_preview_tab.as_ref().is_some_and(|(ws, tab)| {
            ui.is_some_and(|ui| pending_preview_tab_active(ws, tab, ui, transition_in_flight))
        });
        if !keep {
            self.pending_preview_tab = None;
        }
    }

    pub(super) fn pending_preview_tab_for(
        &self,
        workspace_id: &str,
        ui: &Ui,
        transition_in_flight: bool,
    ) -> Option<&str> {
        let (ws, tab) = self.pending_preview_tab.as_ref()?;
        (ws == workspace_id && pending_preview_tab_active(ws, tab, ui, transition_in_flight))
            .then_some(tab.as_str())
    }
}

pub(super) fn pending_preview_tab_active(
    ws: &str,
    tab: &str,
    ui: &Ui,
    transition_in_flight: bool,
) -> bool {
    ui.connected
        && (ui.changing || transition_in_flight)
        && ui
            .selected
            .as_ref()
            .is_some_and(|sel| sel.workspace_id == ws && sel.tab_id != tab)
}

pub(super) fn should_focus_terminal_state(
    has_terminal: bool,
    switcher_open: bool,
    menu_open: bool,
    has_navigation: bool,
    has_creation: bool,
    has_naming: bool,
    leader: bool,
) -> bool {
    has_terminal
        && !switcher_open
        && !menu_open
        && !has_navigation
        && !has_creation
        && !has_naming
        && !leader
}

pub(super) fn should_flush_pending_select(target: &ViewSelection, ui: &Ui) -> bool {
    if ui.selected.as_ref() == Some(target) {
        return false;
    }
    if let Some(inventory) = &ui.inventory {
        let exists = inventory.workspaces.iter().any(|workspace| {
            workspace.workspace_id == target.workspace_id
                && workspace.tabs.iter().any(|tab| {
                    tab.tab_id == target.tab_id
                        && tab.nodes.iter().any(|node| {
                            matches!(
                                &node.body,
                                Some(Node::PaneId(pane_id)) if pane_id == &target.pane_id
                            )
                        })
                })
        });
        if !exists {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::LayoutNodeState;

    #[test]
    fn should_focus_terminal_requires_terminal_and_no_active_overlay_or_leader() {
        assert!(should_focus_terminal_state(
            true, false, false, false, false, false, false
        ));
        assert!(!should_focus_terminal_state(
            false, false, false, false, false, false, false
        ));
        assert!(!should_focus_terminal_state(
            true, true, false, false, false, false, false
        ));
        assert!(!should_focus_terminal_state(
            true, false, true, false, false, false, false
        ));
        assert!(!should_focus_terminal_state(
            true, false, false, true, false, false, false
        ));
        assert!(!should_focus_terminal_state(
            true, false, false, false, true, false, false
        ));
        assert!(!should_focus_terminal_state(
            true, false, false, false, false, true, false
        ));
        assert!(!should_focus_terminal_state(
            true, false, false, false, false, false, true
        ));
    }

    #[test]
    fn should_flush_pending_select_checks_selected_and_inventory_membership() {
        let pane_1 = ViewSelection {
            workspace_id: "ws-1".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-1".into(),
        };
        let pane_2 = ViewSelection {
            workspace_id: "ws-1".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-2".into(),
        };
        let missing = ViewSelection {
            workspace_id: "ws-1".into(),
            tab_id: "tab-1".into(),
            pane_id: "pane-missing".into(),
        };

        let mut ui = chrome::test_ui(true, false, "Attached");
        ui.selected = Some(pane_2.clone());
        ui.inventory = Some(Arc::new(Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: "ws-1".into(),
                tabs: vec![TabState {
                    tab_id: "tab-1".into(),
                    nodes: vec![
                        LayoutNodeState {
                            body: Some(Node::PaneId("pane-1".into())),
                            ..Default::default()
                        },
                        LayoutNodeState {
                            body: Some(Node::PaneId("pane-2".into())),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }));

        assert!(should_flush_pending_select(&pane_1, &ui));
        assert!(!should_flush_pending_select(&pane_2, &ui));
        assert!(!should_flush_pending_select(&missing, &ui));
    }
}
