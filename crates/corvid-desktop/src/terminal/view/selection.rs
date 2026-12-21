use std::sync::Arc;
use std::time::Duration;

use corvid_protocol::ansi_screen::{Cell as ScreenCell, Screen};
use corvid_protocol::wire::TerminalHistory;
use gpui::{Bounds, Context, Pixels, Point, Window};

use super::history::{self, HistoryPosition};
use super::{CellPosition, CellRange, DisplayedScreen, HistoryOpen, TerminalView};
use crate::terminal::paint::Metrics;
use crate::terminal::session::WheelTarget;

pub(super) enum SelectionBackend {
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

pub(super) struct Selection {
    pub(super) backend: SelectionBackend,
    pub(super) dragging: bool,
    pub(super) link: Option<super::link_policy::LinkTarget>,
}

impl Selection {
    pub(super) fn live(
        displayed: DisplayedScreen,
        anchor: CellPosition,
        link: Option<super::link_policy::LinkTarget>,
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

    pub(super) fn history(
        snapshot: Arc<TerminalHistory>,
        anchor: HistoryPosition,
        link: Option<super::link_policy::LinkTarget>,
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

    pub(super) fn is_empty(&self) -> bool {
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

    pub(super) fn live_displayed(&self) -> Option<(&DisplayedScreen, CellRange)> {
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

    pub(super) fn visible_range(&self, top: usize, visible_rows: u16) -> Option<CellRange> {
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

    pub(super) fn text(&self) -> String {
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

    pub(super) fn drag_to_live(&mut self, new_head: CellPosition, inside: bool) {
        if let SelectionBackend::Live { anchor, head, .. } = &mut self.backend {
            if new_head != *anchor || !inside {
                self.link = None;
            }
            *head = new_head;
        }
    }

    pub(super) fn drag_to_history(&mut self, new_head: HistoryPosition, inside: bool) {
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

    pub(super) fn promote_to_history(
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

    pub(super) fn finish(
        &mut self,
        release: Option<CellPosition>,
        history_top: Option<usize>,
    ) -> Option<super::link_policy::LinkTarget> {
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

impl Selection {
    pub(super) fn is_history(&self) -> bool {
        matches!(self.backend, SelectionBackend::History { .. })
    }

    pub(super) fn is_dragging(&self) -> bool {
        self.dragging
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn select_all_live(displayed: DisplayedScreen) -> Option<Self> {
        let (rows, cols) = displayed.screen.size();
        let last = (rows.get().checked_sub(1)?, cols.get().checked_sub(1)?);
        let mut selection = Self::live(displayed, (0, 0), None);
        selection.dragging = false;
        selection.drag_to_live(last, true);
        Some(selection)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn select_all_history(snapshot: Arc<TerminalHistory>) -> Option<Self> {
        let last_row = snapshot.lines.len().checked_sub(1)?;
        let cols = snapshot.columns.clamp(1, u32::from(u16::MAX)) as u16;
        let last_col = cols.checked_sub(1)?;
        let mut selection = Self::history(snapshot, (0, 0), None);
        selection.dragging = false;
        selection.drag_to_history((last_row, last_col), true);
        Some(selection)
    }
}

impl TerminalView {
    pub(super) fn is_dragging_selection(&self) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| selection.dragging)
    }

    pub(super) fn stop_autoscroll(&mut self) {
        self.autoscroll_task = None;
        self.drag_pointer = None;
        self.selection_scrollback_unavailable = false;
    }

    pub(super) fn clear_selection(&mut self) {
        self.selection = None;
        self.stop_autoscroll();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn can_select_all(&self) -> bool {
        if let Some(history) = &self.history {
            return history
                .snapshot_arc()
                .is_some_and(|snapshot| !snapshot.lines.is_empty());
        }
        self.session.screen_snapshot(&self.pane).is_some() || self.displayed.borrow().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn select_all(&mut self, cx: &mut Context<Self>) {
        let selection = if let Some(history) = &self.history {
            history
                .snapshot_arc()
                .and_then(Selection::select_all_history)
        } else {
            let screen = self
                .session
                .screen_snapshot(&self.pane)
                .map(|screen| DisplayedScreen {
                    screen,
                    history: false,
                })
                .or_else(|| self.displayed.borrow().clone());
            screen.and_then(Selection::select_all_live)
        };
        if let Some(selection) = selection {
            self.stop_autoscroll();
            self.selection = Some(selection);
            cx.notify();
        }
    }

    pub(super) fn update_drag_autoscroll(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn scroll_during_drag(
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

    pub(super) fn end_selection(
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
            self.open_link(target, window, cx);
        }
    }

    pub(super) fn cancel_link(&mut self) {
        if let Some(selection) = &mut self.selection {
            selection.link = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::session::Grid;
    use gpui::Bounds;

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
                Some(super::super::link_policy::LinkTarget::External(
                    "https://example.test/".into(),
                )),
            )
        };

        let mut click = make_selection();
        assert_eq!(
            click.finish(Some((0, 0)), None),
            Some(super::super::link_policy::LinkTarget::External(
                "https://example.test/".into()
            ))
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
            Some(super::super::link_policy::LinkTarget::External(
                "https://example.test/".into(),
            )),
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
    fn copies_daemon_cup_rendered_wrapped_rows_without_spurious_newlines() {
        let grid = Grid::new(4, 10);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"\x1b[1;1Hhttps://ex\x1b[2;1Hample.com/\x1b[3;1Hnext line");
        parser.set_wrapped_rows(&[0]);

        let select_span = |parser: &corvid_protocol::ansi_screen::Decoder, end_row| {
            let mut selection = Selection::live(
                DisplayedScreen {
                    screen: Arc::new(parser.screen().clone()),
                    history: false,
                },
                (0, 0),
                None,
            );
            selection.dragging = false;
            selection.drag_to_live((end_row, 9), true);
            selection.text()
        };

        assert_eq!(select_span(&parser, 1), "https://example.com/");
        assert_eq!(select_span(&parser, 2), "https://example.com/\nnext line");

        parser.set_wrapped_rows(&[]);
        assert_eq!(select_span(&parser, 1), "https://ex\nample.com/");
    }

    #[test]
    fn select_all_covers_live_screen_and_history_snapshot() {
        let grid = Grid::new(4, 8);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process("한글AB\r\nwrapped12\r\nend".as_bytes());
        let displayed = DisplayedScreen {
            screen: Arc::new(parser.screen().clone()),
            history: false,
        };
        let live = Selection::select_all_live(displayed).expect("live select_all succeeds");
        assert!(!live.is_dragging());
        assert_eq!(live.text(), "한글AB\nwrapped12\nend");

        let snapshot = Arc::new(TerminalHistory {
            columns: 8,
            lines: vec!["first".into(), "second".into(), "third".into()],
            ..Default::default()
        });
        let history =
            Selection::select_all_history(Arc::clone(&snapshot)).expect("history select_all");
        assert!(!history.is_dragging());
        assert_eq!(history.text(), "first\nsecond\nthird");

        let empty = Arc::new(TerminalHistory {
            columns: 8,
            lines: Vec::new(),
            ..Default::default()
        });
        assert!(Selection::select_all_history(empty).is_none());
    }
}
