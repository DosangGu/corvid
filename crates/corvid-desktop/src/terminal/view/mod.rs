use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
    sync::Arc,
};

use corvid_async::oneshot;
use corvid_protocol::ansi_screen::Screen;
use corvid_protocol::history::HistoryNavigation;
use gpui::{
    App, Bounds, ClipboardItem, Context, Div, FocusHandle, HitboxBehavior, IntoElement,
    KeyDownEvent, Keystroke, MouseButton, Pixels, Point, Task, Window, canvas, div, prelude::*,
    rgb,
};

use crate::config::appearance::{Appearance, ui_px};
use crate::config::shortcuts;
use crate::config::terminal_fonts::TerminalFonts;
use crate::terminal::paint::{self as paint, Frame, Metrics, PaintColors};
use crate::terminal::session::{Grid, Session, WheelTarget};
use crate::windows::DesktopWindows;

mod dnd;
mod history;
mod ime;
mod keyboard;
mod link_policy;
mod links;
mod mouse;
mod selection;
mod wheel;
use dnd::ActiveDrop;
use history::History;
use ime::TerminalInput;
use links::LinkHover;
use mouse::MouseCapture;
pub(crate) use mouse::PendingPanePointer;
use selection::Selection;
use wheel::WheelGesture;

type CellPosition = (u16, u16);
type CellRange = Range<CellPosition>;
pub(crate) type SurfaceGeometry = (Bounds<Pixels>, Metrics);
type LeaderTextHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileLinkOpenRequest {
    pub(crate) path: String,
    pub(crate) start_line: Option<u32>,
    pub(crate) end_line: Option<u32>,
    pub(crate) source_uri: Option<String>,
}

pub(crate) type FileLinkHandler = Rc<dyn Fn(FileLinkOpenRequest, &mut Window, &mut App) -> bool>;

pub struct TerminalView {
    focus: FocusHandle,
    session: Session,
    pane: String,
    windows: DesktopWindows,
    marked: String,
    leader_active: bool,
    leader_handler: Option<LeaderTextHandler>,
    file_link_handler: Option<FileLinkHandler>,
    pending_pane_pointer: Option<PendingPanePointer>,
    surface: Cell<Option<SurfaceGeometry>>,
    displayed: RefCell<Option<DisplayedScreen>>,
    link_hover: RefCell<Option<LinkHover>>,
    selection: Option<Selection>,
    drag_pointer: Option<Point<Pixels>>,
    autoscroll_task: Option<Task<()>>,
    selection_scrollback_unavailable: bool,
    mouse_capture: Option<MouseCapture>,
    last_hover_cell: Option<CellPosition>,
    last_hover_pixel: Option<(u16, u16)>,
    history: Option<History>,
    history_request: Option<Task<()>>,
    copy_request: Option<Task<()>>,
    notice: Option<String>,
    notice_task: Option<Task<()>>,
    pending_wheel_back: usize,
    pending_wheel_copy: bool,
    history_epoch: Option<u64>,
    last_focus_active: Option<bool>,
    gesture: WheelGesture,
    active_drop: Option<ActiveDrop>,
    drag_hover: Option<(u16, u16)>,
    _updates: Task<()>,
    _clipboard: Task<()>,
    _notifications: Task<()>,
    _dnd: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryOpen {
    Wheel,
    Browse,
    Search,
    PreviousCommand,
}

#[derive(Clone)]
struct DisplayedScreen {
    screen: Arc<Screen>,
    history: bool,
}

impl TerminalView {
    pub fn new(
        session: Session,
        pane: String,
        windows: DesktopWindows,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut clipboard = session.clipboard_changes();
        let clipboard_task = cx.spawn_in(window, async move |view, cx| {
            while clipboard.changed().await.is_ok() {
                let pending = cx
                    .update(|window, cx| {
                        let view = view.upgrade()?;
                        let view = view.read(cx);
                        let text = view.session.take_clipboard(&view.pane)?;
                        if window.is_window_active() && view.focus.is_focused(window) {
                            Some((text, cx.global::<TerminalFonts>().store()))
                        } else {
                            None
                        }
                    })
                    .ok()
                    .flatten();
                if let Some((text, store)) = pending {
                    let allowed = cx
                        .background_executor()
                        .spawn(async move { store.allows_clipboard_write() })
                        .await;
                    let _ = cx.update(|window, cx| {
                        cx.global::<TerminalFonts>()
                            .sync_clipboard_write_cache(allowed);
                        if allowed
                            && window.is_window_active()
                            && view
                                .upgrade()
                                .is_some_and(|view| view.read(cx).focus.is_focused(window))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                    });
                }
            }
        });
        let mut notifications = session.notification_changes();
        let notifications_task = cx.spawn_in(window, async move |view, cx| {
            while notifications.changed().await.is_ok() {
                let _ = cx.update(|window, cx| {
                    if let Some(view) = view.upgrade() {
                        let window_active = window.is_window_active();
                        let gpui_window_id = window.window_handle().window_id();
                        view.update(cx, |view, _cx| {
                            let Some(notification) = view.session.take_notification(&view.pane)
                            else {
                                return;
                            };
                            match notification.action() {
                                corvid_protocol::wire::TerminalNotificationAction::Show => {
                                    let osc_id = (!notification.id.is_empty())
                                        .then_some(notification.id.as_str());
                                    if let Some((scope_id, target)) =
                                        notification_scope_and_target(view, gpui_window_id)
                                    {
                                        view.windows.send_terminal_osc_notification(
                                            &scope_id,
                                            osc_id,
                                            &notification.title,
                                            &notification.body,
                                            target,
                                            window_active,
                                        );
                                    }
                                }
                                corvid_protocol::wire::TerminalNotificationAction::Close => {
                                    if !notification.id.is_empty()
                                        && let Some((scope_id, _)) =
                                            notification_scope_and_target(view, gpui_window_id)
                                    {
                                        view.windows.dismiss_terminal_osc_notification(
                                            &scope_id,
                                            &notification.id,
                                        );
                                    }
                                }
                                corvid_protocol::wire::TerminalNotificationAction::Unspecified => {}
                            }
                        });
                    }
                });
            }
        });
        let mut dnd_requests = session.dnd_request_changes();
        let dnd_task = cx.spawn_in(window, async move |view, cx| {
            while dnd_requests.changed().await.is_ok() {
                let _ = cx.update(|_, cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |view, cx| {
                            while let Some(request) = view.session.take_dnd_request(&view.pane) {
                                view.handle_dnd_request(request, cx);
                            }
                        });
                    }
                });
            }
        });
        let mut changes = session.screen_changes();
        let updates = cx.spawn_in(window, async move |view, cx| {
            while changes.changed().await.is_ok() {
                // A busy terminal can keep the watch ready and monopolize the UI thread.
                // Consume the latest update at the next frame before waiting for more output.
                let view = view.clone();
                let (complete, frame) = oneshot::channel();
                cx.on_next_frame(move |_, cx| {
                    changes.borrow_and_update();
                    if view
                        .update(cx, |view, cx| {
                            if !view.session.is_active_pane(&view.pane) {
                                return;
                            }
                            if view.mouse_capture.is_some_and(|capture| {
                                capture.is_stale(view.session.wheel_target(&view.pane))
                            }) {
                                view.mouse_capture = None;
                            }
                            if let Some(epoch) = view.history_epoch
                                && view
                                    .session
                                    .wheel_target(&view.pane)
                                    .is_none_or(|route| route.0 != epoch)
                            {
                                view.clear_history();
                                view.clear_selection();
                            }
                            let current_epoch = view.session.view_epoch();
                            view.expire_active_drop(current_epoch);
                            if view.history.is_none() && view.selection.is_none() {
                                cx.notify();
                            }
                        })
                        .is_ok()
                    {
                        let _ = complete.send(changes);
                    }
                });
                let Ok(receiver) = frame.await else {
                    break;
                };
                changes = receiver;
            }
        });
        Self {
            focus: cx.focus_handle(),
            session,
            pane,
            windows,
            marked: String::new(),
            leader_active: false,
            leader_handler: None,
            file_link_handler: None,
            pending_pane_pointer: None,
            surface: Cell::new(None),
            displayed: RefCell::new(None),
            link_hover: RefCell::new(None),
            selection: None,
            drag_pointer: None,
            autoscroll_task: None,
            selection_scrollback_unavailable: false,
            mouse_capture: None,
            last_hover_cell: None,
            last_hover_pixel: None,
            history: None,
            history_request: None,
            copy_request: None,
            notice: None,
            notice_task: None,
            pending_wheel_back: 0,
            pending_wheel_copy: false,
            history_epoch: None,
            last_focus_active: None,
            gesture: WheelGesture::default(),
            active_drop: None,
            drag_hover: None,
            _updates: updates,
            _clipboard: clipboard_task,
            _notifications: notifications_task,
            _dnd: dnd_task,
        }
    }

    pub(crate) fn switch_pane(
        &mut self,
        pane: String,
        pending: Option<PendingPanePointer>,
        leader_active: bool,
    ) {
        self.pane = pane;
        self.leader_active = leader_active;
        self.pending_pane_pointer = pending;
        self.surface.set(None);
        self.displayed.replace(None);
        self.link_hover.replace(None);
        self.clear_selection();
        self.mouse_capture = None;
        self.last_hover_cell = None;
        self.last_hover_pixel = None;
        self.clear_history();
        self.copy_request = None;
        self.notice = None;
        self.notice_task = None;
        self.last_focus_active = None;
        self.gesture = WheelGesture::default();
        self.active_drop = None;
        self.drag_hover = None;
        self.session.acknowledge_pane_sync(&self.pane);
    }

    pub(crate) fn set_leader_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.leader_active != active {
            self.leader_active = active;
            cx.notify();
        }
    }

    pub(crate) fn set_leader_handler(&mut self, handler: LeaderTextHandler) {
        self.leader_handler = Some(handler);
    }

    pub(crate) fn set_file_link_handler(&mut self, handler: FileLinkHandler) {
        self.file_link_handler = Some(handler);
    }

    fn can_preview_in_file_viewer(&self) -> bool {
        let ui = self.session.ui();
        self.file_link_handler.is_some()
            && ui.connected
            && !ui.changing
            && ui.plugin_panes_supported
            && self
                .windows
                .plugin_snapshot()
                .registry
                .file_viewer_pane()
                .is_some()
    }

    fn try_open_in_file_viewer(
        &self,
        path: &str,
        anchor: Option<link_policy::FileLineAnchor>,
        source_uri: Option<&str>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(handler) = self.file_link_handler.clone() else {
            return false;
        };
        handler(
            FileLinkOpenRequest {
                path: path.to_owned(),
                start_line: anchor.map(|a| a.start_line),
                end_line: anchor.and_then(|a| a.end_line),
                source_uri: source_uri.map(str::to_owned),
            },
            window,
            cx,
        )
    }

    fn explicit_history_browse(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(|history| history.search.is_none() && !history.wheel_browse)
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = read_clipboard_text(cx) else {
            return;
        };
        if text.len() > corvid_core::MAX_PASTE_BYTES {
            self.set_notice(corvid_core::PASTE_LIMIT_NOTICE, cx);
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text: String = text
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
        if text.len() > corvid_core::MAX_PASTE_BYTES {
            self.set_notice(corvid_core::PASTE_LIMIT_NOTICE, cx);
            return;
        }
        if !corvid_vt::is_safe_paste(&text) {
            self.set_notice("Pasted multi-line text", cx);
        }
        self.session
            .send_terminal_input(&self.pane, text.into_bytes(), true);
    }

    pub(crate) fn jump_previous_command(&mut self, cx: &mut Context<Self>) {
        let height = self.visible_rows();
        if let Some(history) = &mut self.history {
            history.jump_command(true, height);
            self.selection = None;
            cx.notify();
            return;
        }
        self.open_history(HistoryOpen::PreviousCommand, 0, cx);
    }

    pub(crate) fn copy_command_output(&mut self, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.history {
            match history.copy_command_output() {
                Ok(output) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(output.text));
                    history.nav.notice = Some(
                        if output.truncated {
                            "Copied output (older rows omitted)"
                        } else {
                            "Copied command output"
                        }
                        .into(),
                    );
                }
                Err(corvid_protocol::history::CommandOutputError::NoCommands) => {
                    history.nav.notice = Some("No command markers in this terminal.".into());
                }
                Err(corvid_protocol::history::CommandOutputError::NoOutput) => {
                    history.nav.notice = Some("Last command produced no output.".into());
                }
            }
            cx.notify();
            return;
        }

        let route = self.session.wheel_target(&self.pane);
        let Some(receive) = self.session.history(&self.pane, false) else {
            self.set_notice("Terminal history is unavailable.", cx);
            return;
        };
        self.copy_request = Some(cx.spawn(async move |view, cx| {
            let result = receive
                .await
                .unwrap_or_else(|_| Err("The terminal connection ended.".into()));
            let _ = view.update(cx, |view, cx| {
                let current = view.session.wheel_target(&view.pane);
                if current.map(|r| r.0) != route.map(|r| r.0) {
                    return;
                }
                match result {
                    Ok(snapshot) => {
                        if snapshot.alternate_screen == Some(true) {
                            view.set_notice(
                                "Command history is unavailable on the alternate screen.",
                                cx,
                            );
                            return;
                        }
                        match corvid_protocol::history::last_command_output(&snapshot) {
                            Ok(output) => {
                                cx.write_to_clipboard(ClipboardItem::new_string(output.text));
                                view.set_notice(
                                    if output.truncated {
                                        "Copied last command output (older rows omitted)"
                                    } else {
                                        "Copied last command output"
                                    },
                                    cx,
                                );
                            }
                            Err(corvid_protocol::history::CommandOutputError::NoCommands) => {
                                view.set_notice("No command markers in this terminal.", cx);
                            }
                            Err(corvid_protocol::history::CommandOutputError::NoOutput) => {
                                view.set_notice("Last command produced no output.", cx);
                            }
                        }
                    }
                    Err(message) => view.set_notice(message, cx),
                }
            });
        }));
    }

    fn set_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.notice = Some(text.into());
        self.notice_task = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            let _ = view.update(cx, |view, cx| {
                view.notice = None;
                view.notice_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(crate) fn open_history_command(&mut self, search: bool, cx: &mut Context<Self>) {
        let mode = if search {
            HistoryOpen::Search
        } else {
            HistoryOpen::Browse
        };
        self.open_history(
            mode,
            if search {
                0
            } else {
                self.visible_rows() as isize
            },
            cx,
        );
    }

    fn open_history(&mut self, mode: HistoryOpen, back: isize, cx: &mut Context<Self>) {
        let route = self.session.wheel_target(&self.pane);
        let wheel = mode == HistoryOpen::Wheel;
        self.notice = None;
        self.notice_task = None;
        self.pending_wheel_copy = false;
        let shell_only =
            wheel && route.is_some_and(|(_, owner)| owner == WheelTarget::LegacyScrollback);
        self.history_epoch = route.map(|route| route.0);
        let height = self.visible_rows();
        if wheel {
            self.pending_wheel_back = back as usize;
        } else {
            self.pending_wheel_back = 0;
            self.selection = None;
            self.mouse_capture = None;
            self.marked.clear();
            let mut history = History::new(mode == HistoryOpen::Search);
            history.scroll(-back, height);
            self.history = Some(history);
        }
        let Some(receive) = self.session.history(&self.pane, shell_only) else {
            self.pending_wheel_back = 0;
            if let Some(history) = &mut self.history {
                history.loaded(Err("Terminal history is unavailable.".into()), height);
            }
            cx.notify();
            return;
        };
        self.history_request = Some(cx.spawn(async move |view, cx| {
            let result = receive
                .await
                .unwrap_or_else(|_| Err("The terminal connection ended.".into()));
            let _ = view.update(cx, |view, cx| {
                let height = view.visible_rows();
                let current = view.session.wheel_target(&view.pane);
                if current.map(|r| r.0) != route.map(|r| r.0) {
                    view.clear_history();
                } else if wheel {
                    let back = std::mem::take(&mut view.pending_wheel_back);
                    let copy = std::mem::take(&mut view.pending_wheel_copy);
                    if route == current
                        && let Some(history) = History::from_wheel(result, back, height, shell_only)
                    {
                        if view.is_dragging_selection() {
                            if let Some(snapshot) = history.snapshot_arc() {
                                let base_top = HistoryNavigation::max_top(&snapshot, height);
                                let new_top = history.top(height);
                                let (ptr_row, ptr_col) = view
                                    .drag_pointer
                                    .zip(view.surface.get())
                                    .map_or((0, 0), |(ptr, (bounds, metrics))| {
                                        metrics.position(bounds, ptr)
                                    });
                                let head = (new_top.saturating_add(usize::from(ptr_row)), ptr_col);
                                if let Some(selection) = view.selection.as_mut() {
                                    selection.promote_to_history(snapshot, base_top, head);
                                }
                            }
                        } else {
                            view.clear_selection();
                        }
                        view.mouse_capture = None;
                        view.marked.clear();
                        view.history = Some(history);
                    } else {
                        view.history_epoch = None;
                        if view.is_dragging_selection() {
                            view.selection_scrollback_unavailable = true;
                            view.autoscroll_task = None;
                        }
                    }
                    if copy && route == current {
                        view.copy_visible(cx);
                    }
                } else if let Some(history) = &mut view.history {
                    if mode == HistoryOpen::PreviousCommand {
                        match &result {
                            Ok(snapshot) if snapshot.alternate_screen == Some(true) => {
                                view.clear_history();
                                view.set_notice(
                                    "Command history is unavailable on the alternate screen.",
                                    cx,
                                );
                                return;
                            }
                            Ok(_) => {
                                history.loaded(result, height);
                                if !history.jump_command(true, height) {
                                    view.clear_history();
                                    view.set_notice("No command markers in this terminal.", cx);
                                }
                            }
                            Err(_) => {
                                history.loaded(result, height);
                            }
                        }
                    } else {
                        history.loaded(result, height);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn clear_history(&mut self) {
        self.history = None;
        self.history_request = None;
        self.pending_wheel_back = 0;
        self.pending_wheel_copy = false;
        self.history_epoch = None;
        self.marked.clear();
    }

    fn wheel_browse(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(|h| h.wheel_browse && h.search.is_none())
    }

    fn cancel_pending_wheel(&mut self) {
        if self.pending_wheel_back > 0 {
            self.history_epoch = None;
            self.history_request = None;
            self.pending_wheel_back = 0;
            self.pending_wheel_copy = false;
        }
    }

    fn move_in_history(&mut self, rows: isize, height: usize) {
        if let Some(history) = &mut self.history
            && (history.scroll(rows, height) == corvid_protocol::history::ScrollOutcome::ExitToLive
                || (!history.is_loaded() && rows > 0 && history.at_bottom(height)))
        {
            self.clear_history();
            self.clear_selection();
            return;
        }
        if !self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.is_history())
        {
            self.clear_selection();
        }
    }

    fn visible_rows(&self) -> usize {
        self.surface.get().map_or(1, |(bounds, metrics)| {
            usize::from(metrics.grid(bounds).rows.get())
        })
    }

    fn copy_visible(&self, cx: &mut Context<Self>) {
        let contents = self.selection.as_ref().map(Selection::text).or_else(|| {
            if let Some(history) = &self.history {
                let (bounds, metrics) = self.surface.get()?;
                history
                    .screen(metrics.grid(bounds))
                    .map(|(screen, _)| screen.contents())
            } else {
                self.session.screen(&self.pane, Screen::contents)
            }
        });
        if let Some(text) = contents {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn history_browse_shortcut(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        let height = self.visible_rows();
        let Some(history) = &mut self.history else {
            return false;
        };
        if history.search.is_some() {
            return false;
        }
        match name {
            "[" | "p" => {
                let _ = history.jump_command(true, height);
            }
            "]" | "n" => {
                let _ = history.jump_command(false, height);
            }
            "c" => {
                self.copy_command_output(cx);
                return true;
            }
            "q" => {
                self.clear_history();
                self.clear_selection();
                cx.notify();
                return true;
            }
            "k" => {
                let _ = history.scroll(-1, height);
            }
            "j" => self.move_in_history(1, height),
            _ => return false,
        }
        self.clear_selection();
        cx.notify();
        true
    }

    fn history_key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        let height = self.visible_rows();
        if key.key == "escape" {
            self.stop_autoscroll();
            if self.selection.take().is_none() {
                self.clear_history();
            }
            cx.notify();
            return true;
        }
        let command = cfg!(target_os = "macos") && key.modifiers.platform;
        let name = shortcuts::key(key);
        let control = key.modifiers.control || command;
        let shift = key.modifiers.shift || command;
        if !control
            && (!shift || matches!(name, "[" | "]"))
            && self.history_browse_shortcut(name, cx)
        {
            return true;
        }
        let Some(history) = &mut self.history else {
            return false;
        };
        match (name, control, shift) {
            ("c", true, true) => {
                self.copy_visible(cx);
                return true;
            }
            ("v", true, _) if history.search.is_some() => {
                if let Some(text) = read_clipboard_text(cx) {
                    history.edit_query(Some(&text));
                }
            }
            ("backspace", false, _) if history.search.is_some() => history.edit_query(None),
            ("enter", false, shift) if history.search.is_some() => history.find(shift),
            ("up", false, true) if history.search.is_none() => {
                history.jump_command(true, height);
            }
            ("down", false, true) if history.search.is_none() => {
                history.jump_command(false, height);
            }
            ("up", false, _) => {
                let _ = history.scroll(-1, height);
            }
            ("down", false, _) => self.move_in_history(1, height),
            ("pageup", _, _) => {
                let _ = history.scroll(-(height as isize), height);
            }
            ("pagedown", _, _) => self.move_in_history(height as isize, height),
            ("home", _, _) => {
                let _ = history.scroll(isize::MIN, height);
            }
            ("end", _, _) => self.move_in_history(isize::MAX, height),
            _ => return false,
        }
        self.clear_selection();
        cx.notify();
        true
    }

    #[cfg(target_os = "macos")]
    fn can_paste_from_menu(&self) -> bool {
        self.marked.is_empty() && !self.explicit_history_browse()
    }

    #[cfg(target_os = "macos")]
    fn handle_copy_action(&mut self, cx: &mut Context<Self>) {
        self.cancel_link();
        if self.pending_wheel_back > 0 && self.marked.is_empty() {
            self.pending_wheel_copy = true;
            return;
        }
        self.cancel_pending_wheel();
        if !self.marked.is_empty() {
            return;
        }
        self.copy_visible(cx);
    }

    #[cfg(target_os = "macos")]
    fn handle_paste_action(&mut self, cx: &mut Context<Self>) {
        self.cancel_link();
        self.cancel_pending_wheel();
        if !self.marked.is_empty() {
            return;
        }
        if let Some(history) = &mut self.history {
            if history.search.is_some() {
                if let Some(text) = read_clipboard_text(cx) {
                    history.edit_query(Some(&text));
                    self.clear_selection();
                    cx.notify();
                }
                return;
            }
            if !self.wheel_browse() {
                return;
            }
            self.clear_history();
            self.clear_selection();
            cx.notify();
        }
        self.clear_selection();
        self.paste(cx);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.cancel_link();
        if self.notice.take().is_some() {
            self.notice_task = None;
            cx.notify();
        }
        let key = &event.keystroke;
        let name = shortcuts::key(key);
        let modifiers = key.modifiers;
        let edit_shortcut = modifiers == gpui::Modifiers::control_shift()
            || (cfg!(target_os = "macos") && modifiers == gpui::Modifiers::command());
        if self.pending_wheel_back > 0 && self.marked.is_empty() {
            // The history reply can arrive after the next two keyboard events.
            if key.key == "home" && !modifiers.modified() {
                self.pending_wheel_back = isize::MAX as usize;
                cx.stop_propagation();
                return;
            }
            if name == "c" && edit_shortcut {
                self.pending_wheel_copy = true;
                cx.stop_propagation();
                return;
            }
        }
        self.cancel_pending_wheel();
        if !self.marked.is_empty() {
            return;
        }
        if self.history.is_some() {
            if self.history_key(key, cx) {
                cx.stop_propagation();
                return;
            }
            if !self.wheel_browse() {
                return;
            }
            self.clear_history();
            self.clear_selection();
            cx.notify();
        }
        if edit_shortcut && name == "v" {
            self.clear_selection();
            self.paste(cx);
            cx.notify();
        } else if edit_shortcut && name == "c" {
            self.copy_visible(cx);
        } else if key.key == "escape" && !modifiers.modified() && self.selection.take().is_some() {
            self.stop_autoscroll();
            cx.notify();
        } else {
            let (cursor, keypad) = self
                .session
                .screen(&self.pane, |s| (s.application_cursor, s.application_keypad))
                .unwrap_or_default();
            let kitty_flags = self.session.kitty_keyboard_flags(&self.pane);
            let Some(bytes) = keyboard::encode(key, cursor, keypad, kitty_flags) else {
                return;
            };
            self.clear_selection();
            cx.notify();
            self.session.send_terminal_input(&self.pane, bytes, false);
        }
        cx.stop_propagation();
    }

    fn key_up(&mut self, event: &gpui::KeyUpEvent, window: &mut Window, _: &mut Context<Self>) {
        if !window.is_window_active()
            || !self.focus.is_focused(window)
            || !self.marked.is_empty()
            || self.history.is_some()
            || self.leader_active
        {
            return;
        }
        let kitty_flags = self.session.kitty_keyboard_flags(&self.pane);
        if kitty_flags & 2 == 0 {
            return;
        }
        let (cursor, keypad) = self
            .session
            .screen(&self.pane, |s| (s.application_cursor, s.application_keypad))
            .unwrap_or_default();
        if let Some(bytes) = keyboard::encode_release(&event.keystroke, cursor, keypad, kitty_flags)
        {
            self.session.send_terminal_input(&self.pane, bytes, false);
        }
    }

    fn display(&self, grid: Grid) -> Option<(DisplayedScreen, Option<CellRange>)> {
        if let Some(selection) = &self.selection
            && let Some((displayed, range)) = selection.live_displayed()
        {
            return Some((displayed.clone(), Some(range)));
        }
        if let Some(history) = &self.history {
            let (screen, hit) = history.screen(grid)?;
            let height = usize::from(grid.rows.get());
            let highlight = self
                .selection
                .as_ref()
                .and_then(|selection| selection.visible_range(history.top(height), grid.rows.get()))
                .or(hit);
            let displayed = DisplayedScreen {
                screen: Arc::new(screen),
                history: true,
            };
            return Some((displayed, highlight));
        }
        if !self.session.is_active_pane(&self.pane) {
            return self
                .displayed
                .borrow()
                .clone()
                .map(|displayed| (displayed, None));
        }
        let displayed = DisplayedScreen {
            screen: self.session.screen_snapshot(&self.pane)?,
            history: false,
        };
        Some((displayed, None))
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clear_stale_drag_hover(cx);
        let focused = self.focus.is_focused(window) && window.is_window_active();
        if self.session.active_screen_ready(&self.pane)
            && !self.session.is_changing()
            && self.last_focus_active != Some(focused)
        {
            self.last_focus_active = Some(focused);
            if self.session.focus_events(&self.pane) {
                let seq = if focused { b"\x1b[I" } else { b"\x1b[O" };
                self.session.send(&self.pane, seq.to_vec(), false);
            }
        }
        self.try_dispatch_pending_pane_pointer(window, cx);
        let palette = cx.global::<Appearance>().palette();
        let effective_bg = self
            .session
            .terminal_colors(&self.pane)
            .and_then(|colors| colors.background_rgb)
            .unwrap_or(palette.terminal_bg);
        let view = cx.entity();
        let focus = self.focus.clone();
        let surface = canvas(
            move |bounds, window, cx| {
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let family = cx.global::<TerminalFonts>().current().clone();
                let appearance = cx.global::<Appearance>();
                let font_size = appearance.terminal_size();
                let palette = appearance.palette();
                let metrics = Metrics::measure(window, &family, font_size);
                let grid = metrics.grid(bounds);
                let terminal = view.read(cx);
                let paint_colors = PaintColors::from_effective(
                    palette.terminal_bg,
                    palette.terminal_fg,
                    terminal.session.terminal_colors(&terminal.pane).as_ref(),
                );
                terminal.surface.set(Some((bounds, metrics)));
                if terminal.history.is_none() {
                    terminal.session.resize(&terminal.pane, grid);
                }
                let frame = if let Some((displayed, highlight)) = terminal.display(grid) {
                    let mut frame = Frame::with_colors(
                        &displayed.screen,
                        grid,
                        highlight.as_ref(),
                        paint_colors,
                    );
                    if terminal.history.is_none() {
                        frame.images = terminal.session.resolved_image_placements(&terminal.pane);
                        frame.image_cell_size = terminal.session.pane_cell_size(&terminal.pane);
                    }
                    // Hit testing needs the painted screen even when newer output is available.
                    terminal.displayed.replace(Some(displayed));
                    frame
                } else {
                    terminal.displayed.replace(None);
                    Frame::default()
                };
                (
                    view,
                    metrics,
                    frame,
                    terminal.marked.clone(),
                    family,
                    hitbox,
                )
            },
            move |bounds, (view, metrics, frame, marked, family, hitbox), window, cx| {
                let link = if window.is_window_hovered() && hitbox.is_hovered(window) {
                    view.read(cx)
                        .hovered_link(bounds, metrics, window.mouse_position())
                } else {
                    None
                };
                let active = focus.is_focused(window) && window.is_window_active();
                view.read(cx).session.drop_evicted_images(window);
                window.handle_input(
                    &focus,
                    TerminalInput {
                        view: view.downgrade(),
                    },
                    cx,
                );
                frame.paint(
                    bounds,
                    metrics,
                    active.then_some(marked.as_str()),
                    &family,
                    window,
                    cx,
                );
                if let Some(spans) = link {
                    paint::link_underline(bounds, metrics, &spans, window);
                }
            },
        )
        .size_full();
        let hovered_link = self.current_hovered_link();
        let viewer_available = hovered_link
            .as_ref()
            .is_some_and(|link| link.target.is_remote_file())
            && self.can_preview_in_file_viewer();
        let link_preview = hovered_link
            .as_ref()
            .map(|link| link.target.preview_hint_with_viewer(viewer_available));
        let cursor_style = if hovered_link.is_some() {
            Some(gpui::CursorStyle::PointingHand)
        } else {
            self.session
                .pointer_shape(&self.pane)
                .and_then(mouse::pointer_cursor_style)
        };

        let root = terminal_surface(effective_bg)
            .id("daemon-terminal")
            .when_some(cursor_style, |this, style| this.cursor(style))
            .track_focus(&self.focus)
            .on_drag_move::<gpui::ExternalPaths>(cx.listener(|view, event, window, cx| {
                view.handle_external_drag_move(event, window, cx);
            }))
            .on_drop::<gpui::ExternalPaths>(cx.listener(|view, paths, window, cx| {
                view.handle_external_drop(paths, window, cx);
            }))
            .on_key_down(cx.listener(Self::key_down));
        #[cfg(target_os = "macos")]
        let root = root
            .when(self.marked.is_empty(), |this| {
                this.on_action(
                    cx.listener(|view, _: &crate::platform::macos::Copy, _, cx| {
                        view.handle_copy_action(cx);
                    }),
                )
            })
            .when(self.can_paste_from_menu(), |this| {
                this.on_action(
                    cx.listener(|view, _: &crate::platform::macos::Paste, _, cx| {
                        view.handle_paste_action(cx);
                    }),
                )
            })
            .when(self.marked.is_empty() && self.can_select_all(), |this| {
                this.on_action(
                    cx.listener(|view, _: &crate::platform::macos::SelectAll, _, cx| {
                        view.select_all(cx);
                    }),
                )
            });
        root.on_mouse_down(
            MouseButton::Left,
            cx.listener(|view, event, window, cx| {
                view.mouse_down(MouseButton::Left, event, window, cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|view, event, window, cx| {
                view.mouse_down(MouseButton::Middle, event, window, cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|view, event, window, cx| {
                view.mouse_down(MouseButton::Right, event, window, cx);
            }),
        )
        .on_mouse_move(cx.listener(Self::mouse_move))
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            if !*hovered {
                view.clear_link_hover(cx);
            }
        }))
        .on_scroll(cx.listener(Self::scroll_history))
        .on_key_up(cx.listener(Self::key_up))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Left, event, true, window, cx);
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Middle, event, true, window, cx);
            }),
        )
        .on_mouse_up(
            MouseButton::Right,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Right, event, true, window, cx);
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Left, event, false, window, cx);
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Middle, event, false, window, cx);
            }),
        )
        .on_mouse_up_out(
            MouseButton::Right,
            cx.listener(|view, event, window, cx| {
                view.mouse_up(MouseButton::Right, event, false, window, cx);
            }),
        )
        .when_some(self.history.as_ref(), |this, history| {
            this.child(
                div()
                    .flex_shrink_0()
                    .px(ui_px(8.))
                    .py(ui_px(4.))
                    .bg(rgb(palette.panel))
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .text_sm()
                    .text_color(rgb(palette.muted))
                    .overflow_hidden()
                    .child(history.title(&self.marked)),
            )
        })
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .p(ui_px(TERMINAL_PADDING))
                .child(surface)
                .when_some(link_preview, |this, preview| {
                    this.child(
                        div()
                            .absolute()
                            .left(ui_px(4.))
                            .bottom(ui_px(4.))
                            .max_w_full()
                            .px(ui_px(8.))
                            .py(ui_px(3.))
                            .rounded(ui_px(4.))
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x38383f))
                            .text_xs()
                            .text_color(rgb(0xd4d4d8))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(preview),
                    )
                })
                .when(self.history.is_none(), |this| {
                    this.when_some(self.notice.as_ref(), |this, notice| {
                        this.child(
                            div()
                                .id("terminal-notice")
                                .occlude()
                                .absolute()
                                .right(ui_px(4.))
                                .bottom(ui_px(4.))
                                .max_w_full()
                                .px(ui_px(8.))
                                .py(ui_px(4.))
                                .rounded(ui_px(4.))
                                .bg(rgb(palette.active_surface))
                                .border_1()
                                .border_color(rgb(palette.active_border))
                                .shadow_md()
                                .text_xs()
                                .text_color(rgb(palette.text))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(notice.clone()),
                        )
                    })
                }),
        )
    }
}

const TERMINAL_PADDING: f32 = 4.;

fn terminal_surface(background: u32) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_hidden()
        .bg(rgb(background))
}

pub(crate) fn preview(
    session: Session,
    pane: String,
    surface: Option<Rc<Cell<Option<SurfaceGeometry>>>>,
    dimmed: bool,
    cx: &App,
) -> impl IntoElement {
    let palette = cx.global::<Appearance>().palette();
    let effective_bg = session
        .terminal_colors(&pane)
        .and_then(|colors| colors.background_rgb)
        .unwrap_or(palette.terminal_bg);
    let surface_bg = if dimmed {
        paint::dim_pane_background(effective_bg)
    } else {
        effective_bg
    };
    let canvas = canvas(
        move |bounds, window, cx| {
            let family = cx.global::<TerminalFonts>().current().clone();
            let appearance = cx.global::<Appearance>();
            let font_size = appearance.terminal_size();
            let palette = appearance.palette();
            let metrics = Metrics::measure(window, &family, font_size);
            if let Some(surface) = &surface {
                surface.set(Some((bounds, metrics)));
            }
            let grid = metrics.grid(bounds);
            let mut paint_colors = PaintColors::from_effective(
                palette.terminal_bg,
                palette.terminal_fg,
                session.terminal_colors(&pane).as_ref(),
            );
            paint_colors.dimmed = dimmed;
            session.resize_preview(&pane, grid);
            let frame = session
                .preview(&pane, |screen| {
                    Frame::with_colors(screen, grid, None, paint_colors)
                })
                .unwrap_or_default();
            (metrics, frame, family)
        },
        move |bounds, (metrics, frame, family), window, cx| {
            frame.paint(bounds, metrics, None, &family, window, cx);
        },
    )
    .size_full();
    terminal_surface(surface_bg).child(
        div()
            .flex_1()
            .min_h_0()
            .p(ui_px(TERMINAL_PADDING))
            .child(canvas),
    )
}

fn notification_scope_and_target(
    view: &TerminalView,
    gpui_window_id: gpui::WindowId,
) -> Option<(String, crate::platform::notifications::ActivationTarget)> {
    let ui = view.session.ui();
    if !ui.direct_mode
        && let (Some(host_id), Some(epoch), Some(terminal_id)) = (
            ui.host_id
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok()),
            ui.epoch
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok()),
            ui.terminal_id
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok()),
        )
    {
        return Some((
            terminal_id.to_string(),
            crate::platform::notifications::ActivationTarget::Terminal {
                host_id,
                remote_epoch: epoch,
                terminal_id,
            },
        ));
    }
    view.windows
        .window_entry_id(gpui_window_id)
        .map(|window_id| {
            (
                view.pane.clone(),
                crate::platform::notifications::ActivationTarget::Window { window_id },
            )
        })
}

/// Retries reading clipboard text only while the caller reports text is present,
/// absorbing transient `OpenClipboard` access denial from competing Windows listeners.
#[cfg(any(windows, test))]
fn read_clipboard_text_with_retry<F, G>(
    mut read: F,
    mut has_text: G,
    max_retries: usize,
    delay: std::time::Duration,
) -> Option<String>
where
    F: FnMut() -> Option<String>,
    G: FnMut() -> bool,
{
    if let Some(text) = read() {
        return Some(text);
    }
    for _ in 0..max_retries {
        if !has_text() {
            return None;
        }
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if let Some(text) = read() {
            return Some(text);
        }
    }
    None
}

fn read_clipboard_text(cx: &mut App) -> Option<String> {
    #[cfg(windows)]
    {
        let has_unicode_text = || unsafe {
            windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable(
                windows_sys::Win32::System::Ole::CF_UNICODETEXT as u32,
            ) != 0
        };
        let text = read_clipboard_text_with_retry(
            || cx.read_from_clipboard().and_then(|item| item.text()),
            has_unicode_text,
            10,
            std::time::Duration::from_millis(5),
        );
        if text.is_none() && has_unicode_text() {
            eprintln!("corvid: clipboard read failed after retries");
        }
        text
    }
    #[cfg(not(windows))]
    {
        cx.read_from_clipboard().and_then(|item| item.text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_retry_returns_immediately_when_first_read_succeeds() {
        let mut reads = 0;
        let mut checks = 0;
        let text = read_clipboard_text_with_retry(
            || {
                reads += 1;
                Some("ok".to_owned())
            },
            || {
                checks += 1;
                true
            },
            10,
            std::time::Duration::ZERO,
        );
        assert_eq!(text.as_deref(), Some("ok"));
        assert_eq!(reads, 1);
        assert_eq!(checks, 0);
    }

    #[test]
    fn clipboard_retry_stops_immediately_when_no_text_format_is_available() {
        let mut reads = 0;
        let mut checks = 0;
        let text = read_clipboard_text_with_retry(
            || {
                reads += 1;
                None
            },
            || {
                checks += 1;
                false
            },
            10,
            std::time::Duration::ZERO,
        );
        assert_eq!(text, None);
        assert_eq!(reads, 1);
        assert_eq!(checks, 1);
    }

    #[test]
    fn clipboard_retry_recovers_after_transient_contention() {
        let mut reads = 0;
        let mut checks = 0;
        let text = read_clipboard_text_with_retry(
            || {
                reads += 1;
                (reads >= 3).then(|| "ok".to_owned())
            },
            || {
                checks += 1;
                true
            },
            10,
            std::time::Duration::ZERO,
        );
        assert_eq!(text.as_deref(), Some("ok"));
        assert_eq!(reads, 3);
        assert_eq!(checks, 2);
    }
}
