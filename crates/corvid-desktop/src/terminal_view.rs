use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use corvid_async::oneshot;
use corvid_protocol::ansi_screen::{Cell as ScreenCell, Screen};
use corvid_protocol::history::HistoryNavigation;
use corvid_protocol::wire::TerminalHistory;
use gpui::{
    App, Bounds, ClipboardItem, Context, Div, FocusHandle, HitboxBehavior, InputHandler,
    IntoElement, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, Task, UTF16Selection, WeakEntity, Window, canvas,
    div, prelude::*, rgb,
};

use crate::appearance::{Appearance, ui_px};
use crate::shortcuts;
use crate::terminal_fonts::TerminalFonts;
use crate::terminal_paint::{self as paint, Frame, Metrics, PaintColors};
use crate::terminal_session::{
    Grid, MouseAction, MouseButtonCode, MouseEventReport, Session, WheelTarget,
};

mod history;
mod keyboard;
mod links;
mod wheel;
use history::{History, HistoryPosition};
use wheel::WheelGesture;

type CellPosition = (u16, u16);
type CellRange = Range<CellPosition>;
pub(crate) type SurfaceGeometry = (Bounds<Pixels>, Metrics);
type LeaderTextHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

pub struct TerminalView {
    focus: FocusHandle,
    session: Session,
    pane: String,
    marked: String,
    leader_active: bool,
    leader_handler: Option<LeaderTextHandler>,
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
    notice_id: Option<String>,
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

const DND_DROP_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_DND_DIR_HANDLES: usize = 64;

struct ActiveDrop {
    id: u64,
    view_epoch: u64,
    created_at: std::time::Instant,
    paths: Vec<std::path::PathBuf>,
    offered_mimes: Vec<String>,
    dir_handles: std::collections::HashMap<u32, Vec<(bool, String)>>,
}

enum PlannedDndOp {
    Immediate(Option<Vec<u8>>),
    ReadDir {
        handle: u32,
        dir: std::path::PathBuf,
    },
    ReadFile {
        path: std::path::PathBuf,
    },
}

impl ActiveDrop {
    fn is_expired(&self, current_epoch: u64) -> bool {
        self.view_epoch != current_epoch || self.created_at.elapsed() >= DND_DROP_TTL
    }

    fn plan_request(
        &mut self,
        request: &corvid_protocol::wire::TerminalDndRequest,
    ) -> Result<PlannedDndOp, &'static str> {
        if let Some(handle) = request.dir_handle {
            if request.mime_index == 0 {
                self.dir_handles.remove(&handle);
                return Ok(PlannedDndOp::Immediate(None));
            }
            if !self.dir_handles.contains_key(&handle) {
                if self.dir_handles.len() >= MAX_DND_DIR_HANDLES {
                    return Ok(PlannedDndOp::Immediate(Some(
                        corvid_protocol::dnd::encode_dnd_dir_error(
                            handle,
                            request.mime_index,
                            "EACCES",
                        ),
                    )));
                }
                let target_dir = if request.uri_index > 0 {
                    self.paths.get((request.uri_index - 1) as usize)
                } else {
                    self.paths.iter().find(|p| p.is_dir())
                };
                let Some(dir) = target_dir.filter(|p| p.is_dir()) else {
                    return Ok(PlannedDndOp::Immediate(Some(
                        corvid_protocol::dnd::encode_dnd_dir_error(
                            handle,
                            request.mime_index,
                            "ENOENT",
                        ),
                    )));
                };
                return Ok(PlannedDndOp::ReadDir {
                    handle,
                    dir: dir.clone(),
                });
            }
            let Some(entries) = self.dir_handles.get(&handle) else {
                return Ok(PlannedDndOp::Immediate(Some(
                    corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    ),
                )));
            };
            let Some((is_dir, name)) = request
                .mime_index
                .checked_sub(1)
                .and_then(|idx| entries.get(idx as usize))
            else {
                return Ok(PlannedDndOp::Immediate(Some(
                    corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    ),
                )));
            };
            return Ok(PlannedDndOp::Immediate(Some(
                corvid_protocol::dnd::encode_dnd_dir_entry(
                    handle,
                    request.mime_index,
                    *is_dir,
                    name,
                ),
            )));
        }

        let Some(mime) = request
            .mime_index
            .checked_sub(1)
            .and_then(|idx| self.offered_mimes.get(idx as usize))
        else {
            return Err("ENOENT");
        };
        if mime == "text/uri-list" {
            let payload = corvid_protocol::dnd::encode_uri_list(&self.paths).into_bytes();
            return Ok(PlannedDndOp::Immediate(Some(
                corvid_protocol::dnd::encode_dnd_data_chunks(request.mime_index, &payload),
            )));
        }
        let path = if request.uri_index > 0 {
            self.paths
                .get((request.uri_index - 1) as usize)
                .filter(|p| corvid_protocol::dnd::infer_mime_type(p) == mime)
        } else {
            self.paths
                .iter()
                .find(|p| corvid_protocol::dnd::infer_mime_type(p) == mime)
        };
        let Some(path) = path else {
            return Err("ENOENT");
        };
        Ok(PlannedDndOp::ReadFile { path: path.clone() })
    }

    #[cfg(test)]
    fn resolve_request(
        &mut self,
        request: &corvid_protocol::wire::TerminalDndRequest,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        match self.plan_request(request)? {
            PlannedDndOp::Immediate(bytes) => Ok(bytes),
            PlannedDndOp::ReadDir { handle, dir } => {
                let entries = read_dnd_dir(&dir);
                let Some(entries) = entries else {
                    return Ok(Some(corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    )));
                };
                self.dir_handles.insert(handle, entries);
                let Some((is_dir, name)) = request
                    .mime_index
                    .checked_sub(1)
                    .and_then(|idx| self.dir_handles.get(&handle)?.get(idx as usize))
                else {
                    return Ok(Some(corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    )));
                };
                Ok(Some(corvid_protocol::dnd::encode_dnd_dir_entry(
                    handle,
                    request.mime_index,
                    *is_dir,
                    name,
                )))
            }
            PlannedDndOp::ReadFile { path } => {
                let bytes = read_dnd_file(&path)?;
                Ok(Some(corvid_protocol::dnd::encode_dnd_data_chunks(
                    request.mime_index,
                    &bytes,
                )))
            }
        }
    }
}

fn read_dnd_dir(dir: &std::path::Path) -> Option<Vec<(bool, String)>> {
    let read_dir = std::fs::read_dir(dir).ok()?;
    let mut entries: Vec<(bool, String)> = read_dir
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let is_dir = entry.file_type().ok().is_some_and(|ft| ft.is_dir());
            Some((is_dir, name))
        })
        .take(corvid_protocol::dnd::MAX_DND_DIR_ENTRIES)
        .collect();
    entries.sort_by(|a, b| a.1.cmp(&b.1));
    Some(entries)
}

fn read_dnd_file(path: &std::path::Path) -> Result<Vec<u8>, &'static str> {
    use std::io::Read as _;
    let Ok(pre_meta) = std::fs::metadata(path) else {
        return Err("ENOENT");
    };
    if !pre_meta.is_file() {
        return Err("ENOENT");
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Err("ENOENT");
    };
    let Ok(meta) = file.metadata() else {
        return Err("ENOENT");
    };
    if !meta.is_file() {
        return Err("ENOENT");
    }
    if meta.len() > corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES as u64 {
        return Err("EFBIG");
    }
    let mut bytes =
        Vec::with_capacity((meta.len() as usize).min(corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES));
    if file
        .take((corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Err("ENOENT");
    }
    if bytes.len() > corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES {
        return Err("EFBIG");
    }
    Ok(bytes)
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

struct LinkHover {
    screen: Weak<Screen>,
    grid: Grid,
    remote_host: Option<String>,
    cell: CellPosition,
    link: Option<links::Link>,
}

impl LinkHover {
    fn update(
        cache: &mut Option<Self>,
        displayed: &DisplayedScreen,
        grid: Grid,
        remote_host: Option<&str>,
        cell: CellPosition,
    ) -> bool {
        if cache.as_ref().is_some_and(|hover| {
            std::ptr::eq(hover.screen.as_ptr(), Arc::as_ptr(&displayed.screen))
                && hover.grid == grid
                && hover.remote_host.as_deref() == remote_host
                && (hover.cell == cell
                    || hover.link.as_ref().is_some_and(|link| {
                        cell.1 < displayed.screen.size().1.get()
                            && link.spans.iter().any(|range| range.contains(&cell))
                    }))
        }) {
            return false;
        }
        let link = links::at(
            &displayed.screen,
            grid,
            displayed.history,
            remote_host,
            cell,
        );
        let changed = cache.as_ref().and_then(|hover| hover.link.as_ref()) != link.as_ref();
        *cache = Some(Self {
            screen: Arc::downgrade(&displayed.screen),
            grid,
            remote_host: remote_host.map(str::to_owned),
            cell,
            link,
        });
        changed
    }
}

enum SelectionBackend {
    Live {
        displayed: DisplayedScreen,
        anchor: CellPosition,
        head: CellPosition,
    },
    History {
        snapshot: Arc<TerminalHistory>,
        anchor: HistoryPosition,
        head: HistoryPosition,
    },
}

struct Selection {
    backend: SelectionBackend,
    dragging: bool,
    link: Option<links::LinkTarget>,
}

impl Selection {
    fn live(
        displayed: DisplayedScreen,
        anchor: CellPosition,
        link: Option<links::LinkTarget>,
    ) -> Self {
        Self {
            backend: SelectionBackend::Live {
                displayed,
                anchor,
                head: anchor,
            },
            dragging: true,
            link,
        }
    }

    fn history(
        snapshot: Arc<TerminalHistory>,
        anchor: HistoryPosition,
        link: Option<links::LinkTarget>,
    ) -> Self {
        Self {
            backend: SelectionBackend::History {
                snapshot,
                anchor,
                head: anchor,
            },
            dragging: true,
            link,
        }
    }

    fn is_empty(&self) -> bool {
        match &self.backend {
            SelectionBackend::Live { anchor, head, .. } => anchor == head,
            SelectionBackend::History { anchor, head, .. } => anchor == head,
        }
    }

    fn live_cell(screen: &Screen, position: CellPosition) -> CellPosition {
        let (rows, cols) = screen.size();
        let row = position.0.min(rows.get() - 1);
        let mut col = position.1.min(cols.get() - 1);
        if screen
            .cell(row, col)
            .is_some_and(ScreenCell::is_wide_continuation)
        {
            col = col.saturating_sub(1);
        }
        (row, col)
    }

    fn live_range(screen: &Screen, anchor: CellPosition, head: CellPosition) -> CellRange {
        let anchor = Self::live_cell(screen, anchor);
        let head = Self::live_cell(screen, head);
        let (row, col) = anchor.max(head);
        let wide = screen.cell(row, col).is_some_and(ScreenCell::is_wide);
        anchor.min(head)..(row, col + 1 + u16::from(wide))
    }

    fn live_displayed(&self) -> Option<(&DisplayedScreen, CellRange)> {
        let SelectionBackend::Live {
            displayed,
            anchor,
            head,
        } = &self.backend
        else {
            return None;
        };
        Some((
            displayed,
            Self::live_range(&displayed.screen, *anchor, *head),
        ))
    }

    fn visible_range(&self, top: usize, visible_rows: u16) -> Option<CellRange> {
        match &self.backend {
            SelectionBackend::Live {
                displayed,
                anchor,
                head,
            } => Some(Self::live_range(&displayed.screen, *anchor, *head)),
            SelectionBackend::History {
                snapshot,
                anchor,
                head,
            } => {
                let (start, end) = history::selection_bounds(snapshot, *anchor, *head)?;
                let bottom = top.saturating_add(usize::from(visible_rows));
                if end <= (top, 0) || start >= (bottom, 0) {
                    return None;
                }
                let vis_start = if start.0 < top {
                    (0, 0)
                } else {
                    ((start.0 - top) as u16, start.1)
                };
                let vis_end = if end.0 >= bottom {
                    (visible_rows, 0)
                } else {
                    ((end.0 - top) as u16, end.1)
                };
                (vis_start < vis_end).then_some(vis_start..vis_end)
            }
        }
    }

    fn text(&self) -> String {
        match &self.backend {
            SelectionBackend::Live {
                displayed,
                anchor,
                head,
            } => {
                let range = Self::live_range(&displayed.screen, *anchor, *head);
                displayed.screen.contents_between(
                    range.start.0,
                    range.start.1,
                    range.end.0,
                    range.end.1,
                )
            }
            SelectionBackend::History {
                snapshot,
                anchor,
                head,
            } => {
                let Some((start, end)) = history::selection_bounds(snapshot, *anchor, *head) else {
                    return String::new();
                };
                history::contents_between(snapshot, start, end)
            }
        }
    }

    fn drag_to_live(&mut self, new_head: CellPosition, inside: bool) {
        if let SelectionBackend::Live { anchor, head, .. } = &mut self.backend {
            if new_head != *anchor || !inside {
                self.link = None;
            }
            *head = new_head;
        }
    }

    fn drag_to_history(&mut self, new_head: HistoryPosition, inside: bool) {
        if let SelectionBackend::History {
            snapshot,
            anchor,
            head,
        } = &mut self.backend
        {
            let max_row = snapshot.lines.len().saturating_sub(1);
            let clamped = (new_head.0.min(max_row), new_head.1);
            if clamped != *anchor || !inside {
                self.link = None;
            }
            *head = clamped;
        }
    }

    fn promote_to_history(
        &mut self,
        snapshot: Arc<TerminalHistory>,
        base_top: usize,
        head: HistoryPosition,
    ) {
        let SelectionBackend::Live { anchor, .. } = &self.backend else {
            return;
        };
        let max_row = snapshot.lines.len().saturating_sub(1);
        let anchored = (
            base_top.saturating_add(usize::from(anchor.0)).min(max_row),
            anchor.1,
        );
        let head = (head.0.min(max_row), head.1);
        self.link = None;
        self.backend = SelectionBackend::History {
            snapshot,
            anchor: anchored,
            head,
        };
    }

    fn finish(
        &mut self,
        release: Option<CellPosition>,
        history_top: Option<usize>,
    ) -> Option<links::LinkTarget> {
        self.dragging = false;
        let unchanged = match &self.backend {
            SelectionBackend::Live { anchor, head, .. } => {
                head == anchor && release == Some(*anchor)
            }
            SelectionBackend::History { anchor, head, .. } => {
                head == anchor
                    && history_top.zip(release).is_some_and(|(top, cell)| {
                        (top.saturating_add(usize::from(cell.0)), cell.1) == *anchor
                    })
            }
        };
        self.link.take().filter(|_| unchanged)
    }
}

fn drag_scroll_allows_history(target: WheelTarget) -> bool {
    !matches!(target, WheelTarget::Cursor { .. })
}

fn autoscroll_delta(bounds: Bounds<Pixels>, row_height: Pixels, position: Point<Pixels>) -> isize {
    let row_px = f32::from(row_height).max(1.0);
    if position.y < bounds.top() {
        let overshoot = f32::from(bounds.top() - position.y);
        -((1 + (overshoot / (row_px * 2.0)) as isize).min(8))
    } else if position.y >= bounds.bottom() {
        let overshoot = f32::from(position.y - bounds.bottom());
        (1 + (overshoot / (row_px * 2.0)) as isize).min(8)
    } else {
        0
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PendingPaneRelease {
    pub(crate) position: Point<Pixels>,
    pub(crate) modifiers: Modifiers,
    pub(crate) inside: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct PendingPanePointer {
    pub(crate) button: MouseButton,
    pub(crate) position: Point<Pixels>,
    pub(crate) modifiers: Modifiers,
    pub(crate) surface: SurfaceGeometry,
    pub(crate) latest_position: Option<Point<Pixels>>,
    pub(crate) released: Option<PendingPaneRelease>,
    pub(crate) started: Instant,
}

impl PendingPanePointer {
    pub(crate) fn is_expired(&self) -> bool {
        self.started.elapsed() >= Duration::from_secs(2)
    }

    pub(crate) fn record_move(
        &mut self,
        position: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        modifiers: Modifiers,
        inside: bool,
    ) {
        if self.released.is_some() {
            return;
        }
        if pressed_button == Some(self.button) {
            self.latest_position = Some(position);
        } else {
            self.released = Some(PendingPaneRelease {
                position,
                modifiers,
                inside,
            });
        }
    }

    pub(crate) fn record_release(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        modifiers: Modifiers,
        inside: bool,
    ) {
        if self.released.is_none() && self.button == button {
            self.released = Some(PendingPaneRelease {
                position,
                modifiers,
                inside,
            });
        }
    }
}

#[derive(Clone, Copy)]
struct MouseCapture {
    route: (u64, WheelTarget),
    button: MouseButton,
    code: MouseButtonCode,
    cell: CellPosition,
    pixel: (u16, u16),
}

fn link_modifier(modifiers: Modifiers) -> bool {
    modifiers == Modifiers::control()
        || (cfg!(target_os = "macos") && modifiers == Modifiers::command())
}

fn mouse_modifiers(modifiers: Modifiers) -> u8 {
    u8::from(modifiers.shift) * 4 + u8::from(modifiers.alt) * 8 + u8::from(modifiers.control) * 16
}

fn mouse_button_code(button: MouseButton) -> Option<MouseButtonCode> {
    match button {
        MouseButton::Left => Some(MouseButtonCode::Left),
        MouseButton::Middle => Some(MouseButtonCode::Middle),
        MouseButton::Right => Some(MouseButtonCode::Right),
        _ => None,
    }
}

fn mouse_forward_target(
    history_open: bool,
    button: MouseButton,
    modifiers: Modifiers,
    target: Option<(u64, WheelTarget)>,
) -> Option<((u64, WheelTarget), MouseButtonCode)> {
    if history_open || modifiers.shift || (button == MouseButton::Left && link_modifier(modifiers))
    {
        return None;
    }
    let code = mouse_button_code(button)?;
    let route @ (_, WheelTarget::Mouse(_)) = target? else {
        return None;
    };
    Some((route, code))
}

fn hit_cell(
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    position: Point<Pixels>,
) -> Option<CellPosition> {
    if !bounds.contains(&position) {
        return None;
    }
    let (row, col) = metrics.position(bounds, position);
    metrics
        .cell(bounds.origin, row, col, 1)
        .contains(&position)
        .then_some((row, col))
}

fn hit_pixel(bounds: Bounds<Pixels>, metrics: Metrics, position: Point<Pixels>) -> (u16, u16) {
    let relative = position - bounds.origin;
    let scale = metrics.scale_factor();
    let x = ((f32::from(relative.x) * scale).round() as i32).clamp(1, i32::from(u16::MAX)) as u16;
    let y = ((f32::from(relative.y) * scale).round() as i32).clamp(1, i32::from(u16::MAX)) as u16;
    (x, y)
}

impl TerminalView {
    pub fn new(session: Session, pane: String, window: &Window, cx: &mut Context<Self>) -> Self {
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
                        if allowed && window.is_window_active() {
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
                        view.update(cx, |view, cx| {
                            let Some(notification) = view.session.take_notification(&view.pane)
                            else {
                                return;
                            };
                            match notification.action() {
                                corvid_protocol::wire::TerminalNotificationAction::Show => {
                                    let title = notification.title.trim().to_string();
                                    let body = notification.body.trim().replace('\n', " ");
                                    let text = match (title.is_empty(), body.is_empty()) {
                                        (false, false) => format!("{title} — {body}"),
                                        (false, true) => title.clone(),
                                        (true, false) => body.clone(),
                                        (true, true) => return,
                                    };
                                    view.notice_id =
                                        (!notification.id.is_empty()).then_some(notification.id);
                                    view.set_notice(text, cx);
                                    if !window_active {
                                        cx.background_spawn(
                                            crate::os_notifications::send_os_notification(
                                                title, body,
                                            ),
                                        )
                                        .detach();
                                    }
                                }
                                corvid_protocol::wire::TerminalNotificationAction::Close => {
                                    if !notification.id.is_empty()
                                        && view.notice_id.as_deref()
                                            == Some(notification.id.as_str())
                                    {
                                        view.notice = None;
                                        view.notice_id = None;
                                        view.notice_task = None;
                                        cx.notify();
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
                            if view.mouse_capture.is_some_and(|capture| {
                                view.session
                                    .wheel_target(&view.pane)
                                    .is_none_or(|route| route.0 != capture.route.0)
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
                            if view
                                .active_drop
                                .as_ref()
                                .is_some_and(|drop| drop.is_expired(current_epoch))
                            {
                                view.active_drop = None;
                            }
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
            marked: String::new(),
            leader_active: false,
            leader_handler: None,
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
            notice_id: None,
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

    pub(crate) fn set_pending_pane_pointer(&mut self, pending: Option<PendingPanePointer>) {
        self.pending_pane_pointer = pending;
    }

    pub(crate) fn notify_pending_pane_pointer(&self, cx: &mut Context<Self>) {
        if self.pending_pane_pointer.is_some() {
            cx.notify();
        }
    }

    fn try_dispatch_pending_pane_pointer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending_pane_pointer else {
            return false;
        };
        if pending.is_expired() {
            self.pending_pane_pointer = None;
            return false;
        }
        if !self.session.active_screen_ready(&self.pane) || self.session.is_changing() {
            return false;
        }
        let (bounds, metrics) = self.surface.get().unwrap_or(pending.surface);
        let press_cell = metrics.position(bounds, pending.position);
        let press_pixel = hit_pixel(bounds, metrics, pending.position);

        if let Some((route, code)) = mouse_forward_target(
            self.history.is_some(),
            pending.button,
            pending.modifiers,
            self.session.wheel_target(&self.pane),
        ) {
            if !self.session.send_mouse(
                &self.pane,
                route,
                MouseEventReport {
                    button: code,
                    action: MouseAction::Press,
                    cell: press_cell,
                    pixel: Some(press_pixel),
                    modifiers: mouse_modifiers(pending.modifiers),
                },
            ) {
                return false;
            }
            self.pending_pane_pointer = None;
            self.last_hover_cell = None;
            self.clear_selection();
            let tracking = self
                .session
                .mouse_tracking(&self.pane)
                .map(|(_, mode)| mode);
            if matches!(
                tracking,
                Some(corvid_protocol::wire::MouseTrackingMode::X10)
            ) {
                self.mouse_capture = None;
                return true;
            }
            let sgr_pixels = self.session.sgr_pixels_mouse(&self.pane);
            let drag_enabled = matches!(
                tracking,
                Some(
                    corvid_protocol::wire::MouseTrackingMode::Button
                        | corvid_protocol::wire::MouseTrackingMode::Any
                )
            );
            if let Some(release) = pending.released {
                let rel_cell = metrics.position(bounds, release.position);
                let rel_pixel = hit_pixel(bounds, metrics, release.position);
                let moved = if sgr_pixels {
                    rel_pixel != press_pixel
                } else {
                    rel_cell != press_cell
                };
                if moved && drag_enabled {
                    self.session.send_mouse(
                        &self.pane,
                        route,
                        MouseEventReport {
                            button: code,
                            action: MouseAction::Drag,
                            cell: rel_cell,
                            pixel: Some(rel_pixel),
                            modifiers: mouse_modifiers(release.modifiers),
                        },
                    );
                }
                self.session.send_mouse(
                    &self.pane,
                    route,
                    MouseEventReport {
                        button: code,
                        action: MouseAction::Release,
                        cell: rel_cell,
                        pixel: Some(rel_pixel),
                        modifiers: mouse_modifiers(release.modifiers),
                    },
                );
                self.mouse_capture = None;
                return true;
            }
            let mut cur_cell = press_cell;
            let mut cur_pixel = press_pixel;
            if let Some(pos) = pending.latest_position {
                let move_cell = metrics.position(bounds, pos);
                let move_pixel = hit_pixel(bounds, metrics, pos);
                let moved = if sgr_pixels {
                    move_pixel != press_pixel
                } else {
                    move_cell != press_cell
                };
                if moved {
                    cur_cell = move_cell;
                    cur_pixel = move_pixel;
                    if drag_enabled {
                        self.session.send_mouse(
                            &self.pane,
                            route,
                            MouseEventReport {
                                button: code,
                                action: MouseAction::Drag,
                                cell: cur_cell,
                                pixel: Some(cur_pixel),
                                modifiers: mouse_modifiers(pending.modifiers),
                            },
                        );
                    }
                }
            }
            self.mouse_capture = Some(MouseCapture {
                route,
                button: pending.button,
                code,
                cell: cur_cell,
                pixel: cur_pixel,
            });
            return true;
        }

        self.pending_pane_pointer = None;
        self.mouse_capture = None;
        if pending.button != MouseButton::Left {
            return false;
        }
        let displayed = self.displayed.borrow().clone().or_else(|| {
            self.session
                .screen_snapshot(&self.pane)
                .map(|screen| DisplayedScreen {
                    screen,
                    history: false,
                })
        });
        let Some(displayed) = displayed else {
            return false;
        };
        let remote_host = self.session.remote_host_label();
        let link = if link_modifier(pending.modifiers) {
            hit_cell(bounds, metrics, pending.position).and_then(|cell| {
                links::at(
                    &displayed.screen,
                    metrics.grid(bounds),
                    displayed.history,
                    remote_host.as_deref(),
                    cell,
                )
                .map(|link| link.target)
            })
        } else {
            None
        };
        let mut selection = Selection::live(displayed, press_cell, link);
        if let Some(pos) = pending.latest_position {
            selection.drag_to_live(metrics.position(bounds, pos), bounds.contains(&pos));
        }
        self.selection = Some(selection);
        if let Some(release) = pending.released {
            if let Some(selection) = self.selection.as_mut() {
                selection.drag_to_live(
                    metrics.position(bounds, release.position),
                    release.inside && bounds.contains(&release.position),
                );
            }
            let release_cell = (release.inside && link_modifier(release.modifiers))
                .then(|| hit_cell(bounds, metrics, release.position))
                .flatten();
            self.end_selection(release_cell, window, cx);
        } else {
            let drag_pos = pending.latest_position.unwrap_or(pending.position);
            self.drag_pointer = Some(drag_pos);
            self.update_drag_autoscroll(drag_pos, cx);
        }
        true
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

    pub(crate) fn has_marked_text(&self) -> bool {
        !self.marked.is_empty()
    }

    fn commit_marked(&mut self) {
        if self.marked.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.marked);
        if self.leader_active || self.explicit_history_browse() {
            return;
        }
        self.selection = None;
        if let Some(history) = &mut self.history {
            history.edit_query(Some(&text));
        } else {
            self.session
                .send(&self.pane, text.as_bytes().to_vec(), text.len() > 8192);
        }
    }

    fn explicit_history_browse(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(|history| history.search.is_none() && !history.wheel_browse)
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    fn is_dragging_selection(&self) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| selection.dragging)
    }

    fn stop_autoscroll(&mut self) {
        self.autoscroll_task = None;
        self.drag_pointer = None;
        self.selection_scrollback_unavailable = false;
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.stop_autoscroll();
    }

    fn update_drag_autoscroll(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.drag_pointer = Some(position);
        let Some((bounds, metrics)) = self.surface.get() else {
            self.autoscroll_task = None;
            return;
        };
        if autoscroll_delta(bounds, metrics.row, position) == 0 {
            self.autoscroll_task = None;
            return;
        }
        if self.autoscroll_task.is_some() {
            return;
        }
        self.autoscroll_task = Some(cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(45))
                    .await;
                let keep_going = view
                    .update(cx, |view, cx| view.autoscroll_tick(cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn autoscroll_tick(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.is_dragging_selection() {
            self.stop_autoscroll();
            return false;
        }
        let Some(pointer) = self.drag_pointer else {
            self.autoscroll_task = None;
            return false;
        };
        let Some((bounds, metrics)) = self.surface.get() else {
            self.autoscroll_task = None;
            return false;
        };
        let delta = autoscroll_delta(bounds, metrics.row, pointer);
        if delta == 0 {
            self.autoscroll_task = None;
            return false;
        }
        self.scroll_during_drag(delta, pointer, bounds, metrics, cx);
        cx.notify();
        true
    }

    fn scroll_during_drag(
        &mut self,
        rows: isize,
        pointer: Point<Pixels>,
        bounds: Bounds<Pixels>,
        metrics: Metrics,
        cx: &mut Context<Self>,
    ) {
        let height = self.visible_rows();
        let (ptr_row, ptr_col) = metrics.position(bounds, pointer);
        let inside = bounds.contains(&pointer);
        if let Some(history) = &mut self.history {
            // Keep history open and clamped at max_top while dragging so the
            // scrollback anchor is preserved even if the user drags back down.
            let _ = history.scroll(rows, height);
            let top = history.top(height);
            if let Some(selection) = &mut self.selection {
                selection
                    .drag_to_history((top.saturating_add(usize::from(ptr_row)), ptr_col), inside);
            }
            return;
        }
        if self.selection_scrollback_unavailable {
            return;
        }
        let Some((_, live)) = self.session.wheel_target(&self.pane) else {
            return;
        };
        if !drag_scroll_allows_history(live) {
            return;
        }
        if self.pending_wheel_back > 0 {
            let back = self
                .pending_wheel_back
                .saturating_add_signed(-rows)
                .min(isize::MAX as usize);
            if back == 0 {
                self.cancel_pending_wheel();
            } else {
                self.pending_wheel_back = back;
            }
        } else if rows < 0 {
            self.open_history(HistoryOpen::Wheel, -rows, cx);
        }
    }

    fn mouse_down(
        &mut self,
        button: MouseButton,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_pane_pointer = None;
        self.cancel_link();
        self.cancel_pending_wheel();
        self.stop_autoscroll();
        window.focus(&self.focus, cx);
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        self.commit_marked();
        let anchor = metrics.position(bounds, event.position);
        if let Some((route, code)) = mouse_forward_target(
            self.history.is_some(),
            button,
            event.modifiers,
            self.session.wheel_target(&self.pane),
        ) {
            self.last_hover_cell = None;
            let pixel = hit_pixel(bounds, metrics, event.position);
            self.session.send_mouse(
                &self.pane,
                route,
                MouseEventReport {
                    button: code,
                    action: MouseAction::Press,
                    cell: anchor,
                    pixel: Some(pixel),
                    modifiers: mouse_modifiers(event.modifiers),
                },
            );
            self.clear_selection();
            let tracking = self
                .session
                .mouse_tracking(&self.pane)
                .map(|(_, mode)| mode);
            self.mouse_capture = if matches!(
                tracking,
                Some(corvid_protocol::wire::MouseTrackingMode::X10)
            ) {
                None
            } else {
                Some(MouseCapture {
                    route,
                    button,
                    code,
                    cell: anchor,
                    pixel,
                })
            };
            cx.notify();
            return;
        }
        self.mouse_capture = None;
        if button != MouseButton::Left {
            return;
        }
        let displayed = self.displayed.borrow().clone();
        let remote_host = self.session.remote_host_label();
        let history_snapshot = self.history.as_ref().and_then(|history| {
            history
                .snapshot_arc()
                .map(|snap| (snap, history.top(self.visible_rows())))
        });
        self.selection = displayed.map(|displayed| {
            let link = if link_modifier(event.modifiers) {
                hit_cell(bounds, metrics, event.position).and_then(|cell| {
                    links::at(
                        &displayed.screen,
                        metrics.grid(bounds),
                        displayed.history,
                        remote_host.as_deref(),
                        cell,
                    )
                    .map(|link| link.target)
                })
            } else {
                None
            };
            if let Some((snapshot, top)) = history_snapshot {
                Selection::history(
                    snapshot,
                    (top.saturating_add(usize::from(anchor.0)), anchor.1),
                    link,
                )
            } else {
                Selection::live(displayed, anchor, link)
            }
        });
        self.drag_pointer = self.selection.as_ref().map(|_| event.position);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_pane_pointer.as_mut() {
            let (bounds, _) = self.surface.get().unwrap_or(pending.surface);
            pending.record_move(
                event.position,
                event.pressed_button,
                event.modifiers,
                bounds.contains(&event.position),
            );
            return;
        }
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if let Some(capture) = self.mouse_capture {
            if event.pressed_button == Some(capture.button) {
                let cell = metrics.position(bounds, event.position);
                let pixel = hit_pixel(bounds, metrics, event.position);
                let moved = if self.session.sgr_pixels_mouse(&self.pane) {
                    pixel != capture.pixel
                } else {
                    cell != capture.cell
                };
                if moved {
                    if let Some(active) = self.mouse_capture.as_mut() {
                        active.cell = cell;
                        active.pixel = pixel;
                    }
                    let tracking = self
                        .session
                        .mouse_tracking(&self.pane)
                        .map(|(_, mode)| mode);
                    if matches!(
                        tracking,
                        Some(
                            corvid_protocol::wire::MouseTrackingMode::Button
                                | corvid_protocol::wire::MouseTrackingMode::Any
                        )
                    ) {
                        self.session.send_mouse(
                            &self.pane,
                            capture.route,
                            MouseEventReport {
                                button: capture.code,
                                action: MouseAction::Drag,
                                cell,
                                pixel: Some(pixel),
                                modifiers: mouse_modifiers(event.modifiers),
                            },
                        );
                    }
                }
                self.clear_link_hover(cx);
                return;
            }
            self.mouse_capture = None;
        }
        if self.is_dragging_selection() {
            self.last_hover_cell = None;
            self.last_hover_pixel = None;
            let (row, col) = metrics.position(bounds, event.position);
            let inside = bounds.contains(&event.position);
            let history_top = self.history.as_ref().map(|h| h.top(self.visible_rows()));
            if let Some(selection) = self.selection.as_mut() {
                if let Some(top) = history_top {
                    selection.drag_to_history((top.saturating_add(usize::from(row)), col), inside);
                } else {
                    selection.drag_to_live((row, col), inside);
                }
            }
            self.update_drag_autoscroll(event.position, cx);
            cx.notify();
        } else if event.pressed_button.is_none()
            && let Some(cell) = hit_cell(bounds, metrics, event.position)
        {
            let pixel = hit_pixel(bounds, metrics, event.position);
            let hover_moved = if self.session.sgr_pixels_mouse(&self.pane) {
                self.last_hover_pixel != Some(pixel)
            } else {
                self.last_hover_cell != Some(cell)
            };
            if self.history.is_none()
                && matches!(
                    self.session.mouse_tracking(&self.pane),
                    Some((_, corvid_protocol::wire::MouseTrackingMode::Any))
                )
                && let Some(route @ (_, WheelTarget::Mouse(_))) =
                    self.session.wheel_target(&self.pane)
                && hover_moved
            {
                self.last_hover_cell = Some(cell);
                self.last_hover_pixel = Some(pixel);
                self.session.send_mouse(
                    &self.pane,
                    route,
                    MouseEventReport {
                        button: MouseButtonCode::Left,
                        action: MouseAction::Move,
                        cell,
                        pixel: Some(pixel),
                        modifiers: mouse_modifiers(event.modifiers),
                    },
                );
            }
            if let Some(displayed) = self.displayed.borrow().as_ref() {
                let remote_host = self.session.remote_host_label();
                if LinkHover::update(
                    &mut self.link_hover.borrow_mut(),
                    displayed,
                    metrics.grid(bounds),
                    remote_host.as_deref(),
                    cell,
                ) {
                    cx.notify();
                }
            }
        } else {
            self.last_hover_cell = None;
            self.last_hover_pixel = None;
            self.clear_link_hover(cx);
        }
    }

    fn clear_link_hover(&self, cx: &mut Context<Self>) {
        if self
            .link_hover
            .borrow_mut()
            .take()
            .is_some_and(|hover| hover.link.is_some())
        {
            cx.notify();
        }
    }

    fn hovered_link(
        &self,
        bounds: Bounds<Pixels>,
        metrics: Metrics,
        position: Point<Pixels>,
    ) -> Option<Vec<CellRange>> {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.dragging)
        {
            return None;
        }
        let displayed = self.displayed.borrow();
        let displayed = displayed.as_ref()?;
        let mut hover = self.link_hover.borrow_mut();
        // Output can replace a hovered link. Refresh that location without
        // scanning output when the pointer has not found a link.
        hover.as_ref()?.link.as_ref()?;
        let grid = metrics.grid(bounds);
        let remote_host = self.session.remote_host_label();
        LinkHover::update(
            &mut hover,
            displayed,
            grid,
            remote_host.as_deref(),
            hit_cell(bounds, metrics, position)?,
        );
        Some(hover.as_ref()?.link.as_ref()?.spans.clone())
    }

    fn mouse_up(
        &mut self,
        button: MouseButton,
        event: &MouseUpEvent,
        inside: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pending) = self.pending_pane_pointer.as_mut()
            && pending.button == button
        {
            pending.record_release(button, event.position, event.modifiers, inside);
            return;
        }
        if self
            .mouse_capture
            .is_some_and(|capture| capture.button == button)
        {
            let capture = self.mouse_capture.take().unwrap();
            let (cell, pixel) =
                self.surface
                    .get()
                    .map_or((capture.cell, capture.pixel), |(bounds, metrics)| {
                        (
                            metrics.position(bounds, event.position),
                            hit_pixel(bounds, metrics, event.position),
                        )
                    });
            self.session.send_mouse(
                &self.pane,
                capture.route,
                MouseEventReport {
                    button: capture.code,
                    action: MouseAction::Release,
                    cell,
                    pixel: Some(pixel),
                    modifiers: mouse_modifiers(event.modifiers),
                },
            );
            return;
        }
        if button == MouseButton::Left {
            let release = if inside {
                self.surface
                    .get()
                    .filter(|_| link_modifier(event.modifiers))
                    .and_then(|(bounds, metrics)| hit_cell(bounds, metrics, event.position))
            } else {
                None
            };
            self.end_selection(release, window, cx);
        }
    }

    fn end_selection(
        &mut self,
        release: Option<CellPosition>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_autoscroll();
        let history_top = self.history.as_ref().map(|h| h.top(self.visible_rows()));
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.dragging)
        else {
            return;
        };
        let link = selection.finish(release, history_top);
        if selection.is_empty() {
            self.selection = None;
        }
        cx.notify();
        if let Some(target) = link {
            match target {
                links::LinkTarget::External(url) => {
                    if url.starts_with("http://") || url.starts_with("https://") {
                        cx.open_url(&url);
                    } else {
                        let reply = window.prompt(
                            gpui::PromptLevel::Warning,
                            "Open external link?",
                            Some(&format!(
                                "Open this link with an external application?\n\n{url}"
                            )),
                            &[
                                gpui::PromptButton::cancel("Cancel"),
                                gpui::PromptButton::ok("Open"),
                            ],
                            cx,
                        );
                        cx.spawn(async move |_, cx| {
                            if reply.await == Ok(1) {
                                cx.update(|cx| cx.open_url(&url));
                            }
                        })
                        .detach();
                    }
                }
                links::LinkTarget::LocalFile { uri, display } => {
                    let reply = window.prompt(
                        gpui::PromptLevel::Info,
                        "Open local file?",
                        Some(&format!(
                            "Target path:\n{display}\n\nReveal in folder is safer than opening directly."
                        )),
                        &[
                            gpui::PromptButton::cancel("Cancel"),
                            gpui::PromptButton::ok("Reveal in Folder"),
                            gpui::PromptButton::new("Open"),
                        ],
                        cx,
                    );
                    cx.spawn(async move |_, cx| match reply.await {
                        Ok(1) => {
                            cx.update(|cx| cx.reveal_path(std::path::Path::new(&display)));
                        }
                        Ok(2) => {
                            cx.update(|cx| cx.open_url(&uri));
                        }
                        _ => {}
                    })
                    .detach();
                }
                links::LinkTarget::RemoteFile { path, .. } => {
                    cx.write_to_clipboard(ClipboardItem::new_string(path));
                    self.set_notice("Copied remote file path (not opened locally).", cx);
                }
            }
        }
    }

    fn cancel_link(&mut self) {
        if let Some(selection) = &mut self.selection {
            selection.link = None;
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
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
        self.session.send(&self.pane, text.into_bytes(), true);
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
                view.notice_id = None;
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
            .is_some_and(|selection| matches!(selection.backend, SelectionBackend::History { .. }))
        {
            self.clear_selection();
        }
    }

    fn visible_rows(&self) -> usize {
        self.surface.get().map_or(1, |(bounds, metrics)| {
            usize::from(metrics.grid(bounds).rows.get())
        })
    }

    fn scroll_history(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        let Some((epoch, live)) = self.session.wheel_target(&self.pane) else {
            return;
        };
        let owner = if self.history.is_some()
            || self.is_dragging_selection()
            || live == WheelTarget::LegacyScrollback
        {
            WheelTarget::Scrollback
        } else {
            live
        };
        let delta = -(event.delta.pixel_delta(metrics.row).y / metrics.row);
        let Some(rows) =
            self.gesture
                .rows(Instant::now(), event.touch_phase, (epoch, owner), delta)
        else {
            cx.stop_propagation();
            return;
        };
        self.cancel_link();
        if self.is_dragging_selection() {
            self.drag_pointer = Some(event.position);
            self.scroll_during_drag(rows, event.position, bounds, metrics, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if self.history.is_some() {
            self.move_in_history(rows, self.visible_rows());
            if self.history.is_none() {
                self.gesture.finish_at_bottom();
            }
        } else if matches!(live, WheelTarget::Mouse(_) | WheelTarget::Cursor { .. }) {
            self.cancel_pending_wheel();
            let modifiers = mouse_modifiers(event.modifiers);
            self.session.send_wheel(
                &self.pane,
                (epoch, live),
                metrics.position(bounds, event.position),
                Some(hit_pixel(bounds, metrics, event.position)),
                rows,
                modifiers,
            );
            self.clear_selection();
        } else if self.pending_wheel_back > 0 {
            let back = self
                .pending_wheel_back
                .saturating_add_signed(-rows)
                .min(isize::MAX as usize);
            if back == 0 {
                self.cancel_pending_wheel();
                self.gesture.finish_at_bottom();
            } else {
                self.pending_wheel_back = back;
            }
        } else if rows < 0 {
            self.open_history(HistoryOpen::Wheel, -rows, cx);
        }
        cx.notify();
        cx.stop_propagation();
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
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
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
            self.session.send(&self.pane, bytes, false);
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
            self.session.send(&self.pane, bytes, false);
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
        let displayed = DisplayedScreen {
            screen: self.session.screen_snapshot(&self.pane)?,
            history: false,
        };
        Some((displayed, None))
    }

    fn drop_coordinates(&self, pos: Point<Pixels>) -> (u16, u16, u32, u32) {
        if let Some((bounds, metrics)) = self.surface.get() {
            let (r, c) = metrics.position(bounds, pos);
            let rel_x = (pos.x - bounds.origin.x).as_f32().max(0.0) as u32;
            let rel_y = (pos.y - bounds.origin.y).as_f32().max(0.0) as u32;
            (c + 1, r + 1, rel_x, rel_y)
        } else {
            (1, 1, 0, 0)
        }
    }

    fn handle_external_drag_move(
        &mut self,
        event: &gpui::DragMoveEvent<gpui::ExternalPaths>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !event.bounds.contains(&event.event.position) {
            if self.drag_hover.take().is_some() {
                self.session
                    .send(&self.pane, corvid_protocol::dnd::encode_dnd_leave(), false);
            }
            return;
        }
        let paths = event.drag(_cx).paths();
        if paths.is_empty() {
            return;
        }
        let accept_mimes = self.session.dnd_accept_mimes(&self.pane);
        let offered_mimes = offered_mimes_for_paths(&accept_mimes, paths);
        if offered_mimes.is_empty() {
            return;
        }
        let (col, row, x_px, y_px) = self.drop_coordinates(event.event.position);
        if self.drag_hover == Some((col, row)) {
            return;
        }
        self.drag_hover = Some((col, row));
        let bytes = corvid_protocol::dnd::encode_dnd_move(
            i32::from(col),
            i32::from(row),
            x_px,
            y_px,
            &offered_mimes,
        );
        self.session.send(&self.pane, bytes, false);
    }

    fn handle_external_drop(
        &mut self,
        external: &gpui::ExternalPaths,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.drag_hover = None;
        let paths = external.paths();
        if paths.is_empty() {
            return;
        }
        let accept_mimes = self.session.dnd_accept_mimes(&self.pane);
        let offered_mimes = offered_mimes_for_paths(&accept_mimes, paths);
        if offered_mimes.is_empty() {
            let escaped = corvid_protocol::dnd::shell_escape_paths(paths);
            if !escaped.is_empty() {
                self.session.send(&self.pane, escaped.into_bytes(), true);
            }
            return;
        }
        static NEXT_DROP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (col, row, x_px, y_px) = self.drop_coordinates(window.mouse_position());
        self.active_drop = Some(ActiveDrop {
            id: NEXT_DROP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            view_epoch: self.session.view_epoch(),
            created_at: std::time::Instant::now(),
            paths: paths.to_vec(),
            offered_mimes: offered_mimes.clone(),
            dir_handles: std::collections::HashMap::new(),
        });
        let bytes = corvid_protocol::dnd::encode_dnd_drop(col, row, x_px, y_px, &offered_mimes);
        self.session.send(&self.pane, bytes, false);
    }

    fn handle_dnd_request(
        &mut self,
        request: corvid_protocol::wire::TerminalDndRequest,
        cx: &mut Context<Self>,
    ) {
        if request.finish_op.is_some() {
            self.active_drop = None;
            return;
        }
        let current_epoch = self.session.view_epoch();
        if self
            .active_drop
            .as_ref()
            .is_some_and(|drop| drop.is_expired(current_epoch))
        {
            self.active_drop = None;
        }
        let Some(drop) = &mut self.active_drop else {
            let err = if let Some(handle) = request.dir_handle {
                corvid_protocol::dnd::encode_dnd_dir_error(handle, request.mime_index, "ENOENT")
            } else {
                corvid_protocol::dnd::encode_dnd_error(request.mime_index, "ENOENT")
            };
            self.session.send(&self.pane, err, false);
            return;
        };
        let drop_id = drop.id;
        let drop_epoch = drop.view_epoch;
        match drop.plan_request(&request) {
            Ok(PlannedDndOp::Immediate(Some(bytes))) => {
                self.session.send(&self.pane, bytes, false);
            }
            Ok(PlannedDndOp::Immediate(None)) => {}
            Ok(PlannedDndOp::ReadDir { handle, dir }) => {
                let mime_index = request.mime_index;
                cx.spawn(async move |view, cx| {
                    let entries = cx
                        .background_executor()
                        .spawn(async move { read_dnd_dir(&dir) })
                        .await;
                    let _ = view.update(cx, |view, _| {
                        let current_epoch = view.session.view_epoch();
                        let Some(drop) = view.active_drop.as_mut().filter(|d| {
                            d.id == drop_id
                                && d.view_epoch == drop_epoch
                                && !d.is_expired(current_epoch)
                        }) else {
                            return;
                        };
                        let reply = if let Some(entries) = entries {
                            drop.dir_handles.insert(handle, entries);
                            if let Some((is_dir, name)) = mime_index
                                .checked_sub(1)
                                .and_then(|idx| drop.dir_handles.get(&handle)?.get(idx as usize))
                            {
                                corvid_protocol::dnd::encode_dnd_dir_entry(
                                    handle, mime_index, *is_dir, name,
                                )
                            } else {
                                corvid_protocol::dnd::encode_dnd_dir_error(
                                    handle, mime_index, "ENOENT",
                                )
                            }
                        } else {
                            corvid_protocol::dnd::encode_dnd_dir_error(handle, mime_index, "ENOENT")
                        };
                        view.session.send(&view.pane, reply, false);
                    });
                })
                .detach();
            }
            Ok(PlannedDndOp::ReadFile { path }) => {
                let mime_index = request.mime_index;
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { read_dnd_file(&path) })
                        .await;
                    let _ = view.update(cx, |view, _| {
                        let current_epoch = view.session.view_epoch();
                        if view.active_drop.as_ref().is_none_or(|d| {
                            d.id != drop_id
                                || d.view_epoch != drop_epoch
                                || d.is_expired(current_epoch)
                        }) {
                            return;
                        }
                        let reply = match result {
                            Ok(bytes) => {
                                corvid_protocol::dnd::encode_dnd_data_chunks(mime_index, &bytes)
                            }
                            Err(code) => corvid_protocol::dnd::encode_dnd_error(mime_index, code),
                        };
                        view.session.send(&view.pane, reply, false);
                    });
                })
                .detach();
            }
            Err(code) => {
                let err = corvid_protocol::dnd::encode_dnd_error(request.mime_index, code);
                self.session.send(&self.pane, err, false);
            }
        }
    }
}

fn offered_mimes_for_paths(accept_mimes: &[String], paths: &[std::path::PathBuf]) -> Vec<String> {
    let mut offered_mimes = Vec::new();
    if accept_mimes.is_empty() {
        return offered_mimes;
    }
    if mime_accepted(accept_mimes, "text/uri-list") {
        offered_mimes.push("text/uri-list".to_owned());
    }
    for path in paths {
        let mime = corvid_protocol::dnd::infer_mime_type(path);
        if mime_accepted(accept_mimes, mime) && !offered_mimes.iter().any(|m| m == mime) {
            offered_mimes.push(mime.to_owned());
        }
    }
    offered_mimes
}

fn mime_accepted(accept: &[String], mime: &str) -> bool {
    let mime_prefix = mime.split_once('/').map(|(prefix, _)| prefix);
    accept.iter().any(|pattern| {
        if pattern == mime || pattern == "*/*" {
            return true;
        }
        if let (Some(pat_prefix), Some(target_prefix)) = (pattern.strip_suffix("/*"), mime_prefix) {
            return pat_prefix == target_prefix;
        }
        false
    })
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.drag_hover.is_some() && !cx.has_active_drag() {
            self.drag_hover = None;
            self.session
                .send(&self.pane, corvid_protocol::dnd::encode_dnd_leave(), false);
        }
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
                for image in view.read(cx).session.take_evicted_images() {
                    let _ = window.drop_image(image);
                }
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
        let hovered_link = self
            .selection
            .as_ref()
            .is_none_or(|selection| !selection.dragging)
            .then(|| {
                self.link_hover
                    .borrow()
                    .as_ref()
                    .and_then(|hover| hover.link.as_ref())
                    .cloned()
            })
            .flatten();
        let link_preview = hovered_link.as_ref().map(|link| {
            let action = if link.target.is_remote_file() {
                if cfg!(target_os = "macos") {
                    "Cmd+Click to copy path"
                } else {
                    "Ctrl+Click to copy path"
                }
            } else if cfg!(target_os = "macos") {
                "Cmd+Click"
            } else {
                "Ctrl+Click"
            };
            format!("{} · {action}", link.target.preview_label())
        });
        let cursor_style = if hovered_link.is_some() {
            Some(gpui::CursorStyle::PointingHand)
        } else {
            self.session
                .pointer_shape(&self.pane)
                .and_then(pointer_cursor_style)
        };

        terminal_surface(effective_bg)
            .id("daemon-terminal")
            .when_some(cursor_style, |this, style| this.cursor(style))
            .track_focus(&self.focus)
            .on_drag_move::<gpui::ExternalPaths>(cx.listener(|view, event, window, cx| {
                view.handle_external_drag_move(event, window, cx);
            }))
            .on_drop::<gpui::ExternalPaths>(cx.listener(|view, paths, window, cx| {
                view.handle_external_drop(paths, window, cx);
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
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
                        .text_sm()
                        .text_color(rgb(0xa1a1aa))
                        .pb(ui_px(6.))
                        .overflow_hidden()
                        .child(history.title(&self.marked)),
                )
            })
            .when(self.history.is_none(), |this| {
                this.when_some(self.notice.as_ref(), |this, notice| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(rgb(0xa1a1aa))
                            .pb(ui_px(6.))
                            .overflow_hidden()
                            .child(notice.clone()),
                    )
                })
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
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
                    }),
            )
    }
}

fn terminal_surface(background: u32) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .p(ui_px(10.))
        .overflow_hidden()
        .bg(rgb(background))
}

fn pointer_cursor_style(shape: corvid_protocol::wire::PointerShape) -> Option<gpui::CursorStyle> {
    use corvid_protocol::wire::PointerShape;
    match shape {
        PointerShape::Unspecified => None,
        PointerShape::Default => Some(gpui::CursorStyle::Arrow),
        PointerShape::Text => Some(gpui::CursorStyle::IBeam),
        PointerShape::Pointer => Some(gpui::CursorStyle::PointingHand),
        PointerShape::Move | PointerShape::Grabbing => Some(gpui::CursorStyle::ClosedHand),
        PointerShape::Grab => Some(gpui::CursorStyle::OpenHand),
        PointerShape::EwResize => Some(gpui::CursorStyle::ResizeLeftRight),
        PointerShape::NsResize => Some(gpui::CursorStyle::ResizeUpDown),
        PointerShape::NotAllowed | PointerShape::Wait => {
            Some(gpui::CursorStyle::OperationNotAllowed)
        }
        PointerShape::Crosshair => Some(gpui::CursorStyle::Crosshair),
    }
}

pub(crate) fn preview(
    session: Session,
    pane: String,
    surface: Option<Rc<Cell<Option<SurfaceGeometry>>>>,
) -> impl IntoElement {
    let canvas = canvas(
        move |bounds, window, cx| {
            let family = cx.global::<TerminalFonts>().current().clone();
            let font_size = cx.global::<Appearance>().terminal_size();
            let metrics = Metrics::measure(window, &family, font_size);
            if let Some(surface) = &surface {
                surface.set(Some((bounds, metrics)));
            }
            let grid = metrics.grid(bounds);
            let frame = session
                .preview(&pane, |screen| Frame::new(screen, grid))
                .unwrap_or_default();
            (metrics, frame, family)
        },
        move |bounds, (metrics, frame, family), window, cx| {
            frame.paint(bounds, metrics, None, &family, window, cx);
        },
    )
    .size_full();
    terminal_surface(paint::BACKGROUND).child(div().flex_1().min_h_0().child(canvas))
}

// X11 can retain the platform input handler while closing its window asynchronously.
// The terminal view belongs to the workspace and can be released before that cleanup finishes.
struct TerminalInput {
    view: WeakEntity<TerminalView>,
}

impl InputHandler for TerminalInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let view = self.view.upgrade()?;
        let marked = &view.read(cx).marked;
        if marked.is_empty() {
            return None;
        }
        let (clamped, slice) = utf16_slice(marked, range);
        *adjusted_range = Some(clamped);
        Some(slice)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        let view = self.view.upgrade()?;
        let end = view.read(cx).marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let view = self.view.upgrade()?;
        let marked = &view.read(cx).marked;
        (!marked.is_empty()).then(|| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        let _ = self.view.update(cx, |view, cx| {
            view.commit_marked();
            cx.notify();
        });
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        enum Intercept {
            Leader(LeaderTextHandler),
            HistoryBrowse,
        }

        let intercept = self
            .view
            .update(cx, |view, cx| -> Option<Intercept> {
                if view.leader_active && view.marked.is_empty() {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten()
                        .map(Intercept::Leader);
                }
                if view.explicit_history_browse() {
                    if !text.is_empty() {
                        view.history_browse_shortcut(shortcuts::ime_key(text), cx);
                        return Some(Intercept::HistoryBrowse);
                    }
                    return None;
                }
                view.cancel_pending_wheel();
                if view.wheel_browse() {
                    view.clear_history();
                }
                view.marked.clear();
                view.clear_selection();
                if let Some(history) = &mut view.history {
                    history.edit_query(Some(text));
                } else if !text.is_empty() {
                    view.session
                        .send(&view.pane, text.as_bytes().to_vec(), text.len() > 8192);
                }
                cx.notify();
                None
            })
            .ok()
            .flatten();
        match intercept {
            Some(Intercept::Leader(handler)) => {
                shortcuts::cancel_ime_composition(window, cx);
                handler(text, window, cx);
            }
            Some(Intercept::HistoryBrowse) => {
                shortcuts::cancel_ime_composition(window, cx);
            }
            None => {}
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        enum Intercept {
            Leader(LeaderTextHandler),
            HistoryBrowse,
        }

        let intercept = self
            .view
            .update(cx, |view, cx| -> Option<Intercept> {
                if view.leader_active {
                    return (!text.is_empty())
                        .then(|| view.leader_handler.clone())
                        .flatten()
                        .map(Intercept::Leader);
                }
                if view.explicit_history_browse() {
                    if !text.is_empty() {
                        view.history_browse_shortcut(shortcuts::ime_key(text), cx);
                        return Some(Intercept::HistoryBrowse);
                    }
                    return None;
                }
                view.cancel_pending_wheel();
                if view.wheel_browse() {
                    view.clear_history();
                }
                view.marked = text
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(256)
                    .collect();
                cx.notify();
                None
            })
            .ok()
            .flatten();
        match intercept {
            Some(Intercept::Leader(handler)) => {
                shortcuts::cancel_ime_composition(window, cx);
                handler(text, window, cx);
            }
            Some(Intercept::HistoryBrowse) => {
                shortcuts::cancel_ime_composition(window, cx);
            }
            None => {}
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let view = self.view.upgrade()?;
        let view = view.read(cx);
        let (bounds, metrics) = view.surface.get()?;
        let (row, col) = if view.history.is_some() {
            (0, 0)
        } else {
            view.session.screen(&view.pane, Screen::cursor_position)?
        };
        Some(metrics.cell(bounds.origin, row, col, 1))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}

fn utf16_slice(text: &str, range: Range<usize>) -> (Range<usize>, String) {
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    let mut start_utf16 = 0;
    let mut end_utf16 = 0;
    let mut utf16_offset = 0;
    let mut start_found = false;

    for (byte_idx, ch) in text.char_indices() {
        if !start_found && utf16_offset >= range.start {
            start_byte = byte_idx;
            start_utf16 = utf16_offset;
            start_found = true;
        }
        if utf16_offset >= range.end {
            end_byte = byte_idx;
            end_utf16 = utf16_offset;
            break;
        }
        utf16_offset += ch.len_utf16();
    }

    if !start_found {
        start_utf16 = utf16_offset;
        end_utf16 = utf16_offset;
        return (start_utf16..end_utf16, String::new());
    }
    if end_byte == text.len() {
        end_utf16 = utf16_offset;
    }
    if end_byte < start_byte {
        end_byte = start_byte;
        end_utf16 = start_utf16;
    }
    (
        start_utf16..end_utf16,
        text[start_byte..end_byte].to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_session::Grid;

    #[test]
    fn copies_reverse_selection_across_wide_cells_and_soft_wrap() {
        let grid = Grid::new(3, 5);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process("A한BCde\r\nend".as_bytes());
        let mut selection = Selection::live(
            DisplayedScreen {
                screen: Arc::new(parser.screen().clone()),
                history: false,
            },
            (2, 0),
            None,
        );
        selection.dragging = false;
        selection.drag_to_live((0, 2), true);
        assert_eq!(selection.text(), "한BCde\ne");
    }

    #[test]
    fn releases_a_link_only_once_and_never_after_dragging() {
        let grid = Grid::new(2, 32);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"https://example.test/");
        let make_selection = || {
            Selection::live(
                DisplayedScreen {
                    screen: Arc::new(parser.screen().clone()),
                    history: false,
                },
                (0, 0),
                Some(links::LinkTarget::External("https://example.test/".into())),
            )
        };

        let mut click = make_selection();
        assert_eq!(
            click.finish(Some((0, 0)), None),
            Some(links::LinkTarget::External("https://example.test/".into()))
        );
        assert_eq!(click.finish(Some((0, 0)), None), None);
        assert_eq!(make_selection().finish(None, None), None);
        assert_eq!(make_selection().finish(Some((0, 1)), None), None);

        let mut drag = make_selection();
        drag.drag_to_live((0, 5), true);
        assert_eq!(drag.text(), "https:");
        drag.drag_to_live((0, 0), true);
        assert_eq!(drag.finish(Some((0, 0)), None), None);
    }

    #[test]
    fn keeps_the_underline_within_the_hovered_link_and_clears_it_on_new_output() {
        let grid = Grid::new(4, 16);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"https://example.test/path");
        let displayed = DisplayedScreen {
            screen: Arc::new(parser.screen().clone()),
            history: false,
        };
        let mut hover = None;
        assert!(LinkHover::update(
            &mut hover,
            &displayed,
            grid,
            None,
            (0, 2)
        ));
        assert!(!LinkHover::update(
            &mut hover,
            &displayed,
            grid,
            None,
            (1, 3)
        ));
        assert_eq!(hover.as_ref().unwrap().cell, (0, 2));

        let wider_grid = Grid::new(4, 20);
        assert!(LinkHover::update(
            &mut hover,
            &displayed,
            wider_grid,
            None,
            (0, 17)
        ));
        assert!(hover.as_ref().unwrap().link.is_none());
        assert!(LinkHover::update(
            &mut hover,
            &displayed,
            grid,
            None,
            (0, 2)
        ));

        parser.process(b"\x1b[2J\x1b[Hreplacement");
        let updated = DisplayedScreen {
            screen: Arc::new(parser.screen().clone()),
            history: false,
        };
        assert!(LinkHover::update(&mut hover, &updated, grid, None, (0, 2)));
        assert!(hover.as_ref().unwrap().link.is_none());
    }

    #[test]
    fn mouse_modifiers_encodes_shift_alt_and_control_bits() {
        assert_eq!(mouse_modifiers(Modifiers::none()), 0);
        assert_eq!(mouse_modifiers(Modifiers::shift()), 4);
        assert_eq!(mouse_modifiers(Modifiers::alt()), 8);
        assert_eq!(mouse_modifiers(Modifiers::control()), 16);
        assert_eq!(
            mouse_modifiers(Modifiers {
                control: true,
                alt: true,
                shift: true,
                ..Modifiers::none()
            }),
            28
        );
    }

    #[test]
    fn mouse_forward_target_respects_shift_links_and_history() {
        let mouse_route = Some((
            7,
            WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr),
        ));
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::none(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Left,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Middle, Modifiers::alt(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Middle,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Right, Modifiers::control(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Right,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::shift(), mouse_route),
            None
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::control(), mouse_route),
            None
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                mouse_forward_target(false, MouseButton::Left, Modifiers::command(), mouse_route),
                None
            );
        }
        assert_eq!(
            mouse_forward_target(true, MouseButton::Left, Modifiers::none(), mouse_route),
            None
        );
        assert_eq!(
            mouse_forward_target(
                false,
                MouseButton::Left,
                Modifiers::none(),
                Some((7, WheelTarget::Scrollback)),
            ),
            None
        );
    }

    #[test]
    fn maps_korean_ime_jamo_to_history_browse_shortcuts() {
        assert_eq!(shortcuts::ime_key("ㅓ"), "j");
        assert_eq!(shortcuts::ime_key("ㅏ"), "k");
        assert_eq!(shortcuts::ime_key("ㅔ"), "p");
        assert_eq!(shortcuts::ime_key("ㅜ"), "n");
        assert_eq!(shortcuts::ime_key("ㅊ"), "c");
        assert_eq!(shortcuts::ime_key("ㅂ"), "q");
        assert_eq!(shortcuts::ime_key("한글"), "한글");
    }

    #[test]
    fn history_selection_clips_to_viewport_and_promotes_from_live() {
        let snapshot = Arc::new(TerminalHistory {
            columns: 12,
            lines: (0..15).map(|i| format!("line {i:02}")).collect(),
            ..Default::default()
        });
        let grid = Grid::new(3, 12);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"line 12\r\nline 13\r\nline 14");

        let mut selection = Selection::live(
            DisplayedScreen {
                screen: Arc::new(parser.screen().clone()),
                history: false,
            },
            (1, 2),
            Some(links::LinkTarget::External("https://example.test/".into())),
        );
        selection.promote_to_history(Arc::clone(&snapshot), 12, (5, 0));
        assert!(selection.link.is_none());
        assert_eq!(
            selection.text(),
            "line 05\nline 06\nline 07\nline 08\nline 09\nline 10\nline 11\nline 12\nlin"
        );

        // Above viewport
        assert_eq!(selection.visible_range(0, 4), None);
        // Starts above, ends inside
        assert_eq!(selection.visible_range(10, 5), Some((0, 0)..(3, 3)));
        // Spans entire viewport
        assert_eq!(selection.visible_range(7, 3), Some((0, 0)..(3, 0)));
        // Starts inside, ends below
        assert_eq!(selection.visible_range(3, 5), Some((2, 0)..(5, 0)));
        // Below viewport
        assert_eq!(selection.visible_range(14, 3), None);
    }

    #[test]
    fn autoscroll_delta_scales_with_vertical_overshoot() {
        let bounds = Bounds {
            origin: gpui::point(gpui::px(10.0), gpui::px(100.0)),
            size: gpui::size(gpui::px(200.0), gpui::px(80.0)),
        };
        let row_height = gpui::px(16.0);
        // Inside bounds
        assert_eq!(
            autoscroll_delta(
                bounds,
                row_height,
                gpui::point(gpui::px(50.0), gpui::px(120.0))
            ),
            0
        );
        // Just above top edge -> -1
        assert_eq!(
            autoscroll_delta(
                bounds,
                row_height,
                gpui::point(gpui::px(50.0), gpui::px(95.0))
            ),
            -1
        );
        // Far above top edge -> clamped at -8
        assert_eq!(
            autoscroll_delta(
                bounds,
                row_height,
                gpui::point(gpui::px(50.0), gpui::px(-300.0))
            ),
            -8
        );
        // Just below bottom edge -> 1
        assert_eq!(
            autoscroll_delta(
                bounds,
                row_height,
                gpui::point(gpui::px(50.0), gpui::px(180.0))
            ),
            1
        );
        // Far below bottom edge -> clamped at 8
        assert_eq!(
            autoscroll_delta(
                bounds,
                row_height,
                gpui::point(gpui::px(50.0), gpui::px(600.0))
            ),
            8
        );
    }

    #[test]
    fn slices_marked_text_by_utf16_range() {
        assert_eq!(utf16_slice("한글a", 0..2), (0..2, "한글".to_owned()));
        assert_eq!(utf16_slice("한글a", 1..10), (1..3, "글a".to_owned()));
        assert_eq!(utf16_slice("a😀b", 0..3), (0..3, "a😀".to_owned()));
        assert_eq!(utf16_slice("한", 5..8), (1..1, String::new()));
    }

    #[test]
    fn drag_scroll_allows_history_for_mouse_tracking_but_not_cursor_wheel() {
        assert!(drag_scroll_allows_history(WheelTarget::Scrollback));
        assert!(drag_scroll_allows_history(WheelTarget::LegacyScrollback));
        assert!(drag_scroll_allows_history(WheelTarget::Mouse(
            corvid_protocol::wire::WheelEncoding::Sgr
        )));
        assert!(!drag_scroll_allows_history(WheelTarget::Cursor {
            application: true
        }));
    }

    #[test]
    fn active_drop_resolves_uri_list_files_errors_and_directory_handles() {
        let root = std::env::temp_dir().join(format!("corvid-dnd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file = root.join("hello.txt");
        std::fs::write(&file, b"hello dnd").unwrap();

        let mut drop = ActiveDrop {
            id: 1,
            view_epoch: 1,
            created_at: std::time::Instant::now(),
            paths: vec![file.clone(), root.clone()],
            offered_mimes: vec!["text/uri-list".into(), "text/plain".into()],
            dir_handles: std::collections::HashMap::new(),
        };

        // 1. text/uri-list
        let uri_reply = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            })
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&uri_reply).starts_with("\x1b]72;t=r:x=1:m=0;"));

        // 2. text/plain file payload
        let file_reply = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 2,
                uri_index: 1,
                finish_op: None,
                dir_handle: None,
            })
            .unwrap()
            .unwrap();
        assert_eq!(file_reply, b"\x1b]72;t=r:x=2:m=0;aGVsbG8gZG5k\x1b\\");

        // 3. Invalid mime index -> Err("ENOENT")
        assert_eq!(
            drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 99,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );

        // 4. Directory traversal handle: sorted entries ("hello.txt", "sub"), out-of-bounds, and close.
        let entry1 = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(entry1, b"\x1b]72;t=r:Y=7:x=1:o=1:m=0;aGVsbG8udHh0\x1b\\");

        let entry2 = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 2,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(entry2, b"\x1b]72;t=r:Y=7:x=2:o=2:m=0;c3Vi\x1b\\");

        let oob = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 3,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(oob, b"\x1b]72;t=R:Y=7:x=3;ENOENT\x1b\\");

        let closed = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 0,
                uri_index: 0,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap();
        assert_eq!(closed, None);
        assert!(!drop.dir_handles.contains_key(&7));

        // 5. MIME mismatch on multi-file drop must be rejected (ENOENT).
        let secret = root.join("secret.bin");
        std::fs::write(&secret, b"secret").unwrap();
        let mut mime_drop = ActiveDrop {
            id: 2,
            view_epoch: 5,
            created_at: std::time::Instant::now(),
            paths: vec![secret],
            offered_mimes: vec!["image/png".into()],
            dir_handles: std::collections::HashMap::new(),
        };
        assert_eq!(
            mime_drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 1,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );
        assert_eq!(
            mime_drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );
        assert!(mime_drop.is_expired(6));
        assert!(!mime_drop.is_expired(5));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_pane_pointer_tracks_moves_releases_and_expiry() {
        let bounds = Bounds::new(
            gpui::point(gpui::px(10.0), gpui::px(20.0)),
            gpui::size(gpui::px(200.0), gpui::px(100.0)),
        );
        let metrics = Metrics::for_test(gpui::px(8.0), gpui::px(16.0), 1.0);
        let mut pending = PendingPanePointer {
            button: MouseButton::Left,
            position: gpui::point(gpui::px(18.0), gpui::px(36.0)),
            modifiers: Modifiers::none(),
            surface: (bounds, metrics),
            latest_position: None,
            released: None,
            started: Instant::now(),
        };
        assert!(!pending.is_expired());

        // Dragging while the same button is held updates latest_position.
        let drag_pos = gpui::point(gpui::px(42.0), gpui::px(60.0));
        pending.record_move(drag_pos, Some(MouseButton::Left), Modifiers::shift(), true);
        assert_eq!(pending.latest_position, Some(drag_pos));
        assert!(pending.released.is_none());

        // Mismatched button release is ignored.
        pending.record_release(
            MouseButton::Right,
            gpui::point(gpui::px(50.0), gpui::px(60.0)),
            Modifiers::none(),
            true,
        );
        assert!(pending.released.is_none());

        // Matching release is recorded once; subsequent moves/releases are ignored.
        let release_pos = gpui::point(gpui::px(58.0), gpui::px(68.0));
        pending.record_release(MouseButton::Left, release_pos, Modifiers::alt(), true);
        let release = pending.released.expect("release recorded");
        assert_eq!(release.position, release_pos);
        assert_eq!(release.modifiers, Modifiers::alt());
        assert!(release.inside);

        pending.record_move(
            gpui::point(gpui::px(90.0), gpui::px(90.0)),
            Some(MouseButton::Left),
            Modifiers::none(),
            true,
        );
        assert_eq!(pending.latest_position, Some(drag_pos));

        // Move with pressed_button == None synthesizes release (e.g. released outside).
        let mut outside = PendingPanePointer {
            button: MouseButton::Middle,
            position: gpui::point(gpui::px(18.0), gpui::px(36.0)),
            modifiers: Modifiers::none(),
            surface: (bounds, metrics),
            latest_position: None,
            released: None,
            started: Instant::now() - Duration::from_secs(3),
        };
        assert!(outside.is_expired());
        outside.record_move(
            gpui::point(gpui::px(5.0), gpui::px(5.0)),
            None,
            Modifiers::control(),
            false,
        );
        let synth = outside.released.expect("synthesized release");
        assert_eq!(synth.modifiers, Modifiers::control());
        assert!(!synth.inside);
    }

    #[test]
    fn hit_pixel_scales_and_clamps_coordinates() {
        let bounds = Bounds::new(
            gpui::point(gpui::px(10.0), gpui::px(20.0)),
            gpui::size(gpui::px(200.0), gpui::px(100.0)),
        );
        let metrics = Metrics::for_test(gpui::px(8.0), gpui::px(16.0), 2.0);
        assert_eq!(
            hit_pixel(bounds, metrics, gpui::point(gpui::px(10.0), gpui::px(20.0))),
            (1, 1)
        );
        assert_eq!(
            hit_pixel(bounds, metrics, gpui::point(gpui::px(25.5), gpui::px(30.0))),
            (31, 20)
        );
    }
}
