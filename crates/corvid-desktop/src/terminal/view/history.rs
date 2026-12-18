use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::Arc;

use corvid_protocol::ansi_screen::{Cell as ScreenCell, Decoder, Screen};
use corvid_protocol::history::{
    CommandOutput, CommandOutputError, HistoryNavigation, ScrollOutcome, jumpable_commands,
};
use corvid_protocol::wire::TerminalHistory;
use unicode_width::UnicodeWidthChar;

use crate::terminal::session::Grid;

const QUERY_LIMIT: usize = 256;
type CellRange = Range<(u16, u16)>;
pub(super) type HistoryPosition = (usize, u16);

pub(super) struct History {
    result: Option<Result<Arc<TerminalHistory>, String>>,
    pending_back: usize,
    pub(super) wheel_browse: bool,
    pub(super) search: Option<Search>,
    pub(super) nav: HistoryNavigation,
    selected_mark: Option<(usize, Option<String>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SearchHit {
    start_row: usize,
    start_byte: usize,
    end_row: usize,
    end_byte: usize,
}

#[derive(Default)]
pub(super) struct Search {
    query: String,
    hit: Option<SearchHit>,
}

impl History {
    pub(super) fn new(search: bool) -> Self {
        Self {
            result: None,
            pending_back: 0,
            wheel_browse: false,
            search: search.then(Search::default),
            nav: HistoryNavigation {
                top: usize::MAX,
                selected_command: None,
                notice: None,
            },
            selected_mark: None,
        }
    }

    pub(super) fn from_wheel(
        result: Result<TerminalHistory, String>,
        back: usize,
        height: usize,
        shell_only: bool,
    ) -> Option<Self> {
        let snapshot = result.ok()?;
        let eligible = if shell_only {
            snapshot.shell_foreground
        } else {
            snapshot.alternate_screen == Some(false)
        };
        if !eligible || back == 0 || snapshot.lines.len() <= height {
            return None;
        }
        let mut history = Self::new(false);
        history.wheel_browse = true;
        history.pending_back = back;
        history.loaded(Ok(snapshot), height);
        Some(history)
    }

    pub(super) fn loaded(&mut self, result: Result<TerminalHistory, String>, height: usize) {
        let result = result.map(Arc::new);
        if let Ok(snapshot) = &result {
            self.nav.reset_bottom(snapshot, height, self.pending_back);
        } else {
            self.nav = HistoryNavigation::default();
            self.selected_mark = None;
        }
        self.result = Some(result);
        self.find(true);
    }

    pub(super) fn jump_command(&mut self, previous: bool, height: usize) -> bool {
        let Some(snapshot) = self.snapshot().cloned() else {
            return false;
        };
        if snapshot.marks.is_empty() {
            self.selected_mark = None;
            return self.nav.jump_command(&snapshot, previous, height);
        }
        let targets = jump_targets(&snapshot);
        if targets.is_empty() {
            return false;
        }
        let current = if let Some(cmd_idx) = self.nav.selected_command {
            targets
                .iter()
                .position(|target| target.command == Some(cmd_idx))
        } else if let Some((mark_row, _)) = self.selected_mark {
            targets
                .iter()
                .position(|target| target.command.is_none() && target.row == mark_row)
        } else {
            None
        };
        let next = match (current, previous) {
            (None, true) => Some(targets.len() - 1),
            (None, false) => Some(0),
            (Some(idx), true) => idx.checked_sub(1),
            (Some(idx), false) => (idx + 1 < targets.len()).then_some(idx + 1),
        };
        if let Some(idx) = next {
            let target = &targets[idx];
            let max_top = HistoryNavigation::max_top(&snapshot, height);
            self.nav.top = target.row.min(max_top);
            self.nav.notice = None;
            if let Some(cmd_idx) = target.command {
                self.nav.selected_command = Some(cmd_idx);
                self.selected_mark = None;
            } else {
                self.nav.selected_command = None;
                self.selected_mark = Some((target.row, target.mark_label.clone()));
            }
            true
        } else {
            if current.is_some() {
                self.nav.notice = Some(
                    if previous {
                        "At oldest mark"
                    } else {
                        "At newest mark"
                    }
                    .into(),
                );
            }
            false
        }
    }

    pub(super) fn copy_command_output(&mut self) -> Result<CommandOutput, CommandOutputError> {
        let Some(snapshot) = self.snapshot() else {
            return Err(CommandOutputError::NoCommands);
        };
        self.nav.copy_output(snapshot)
    }

    pub(super) fn title(&self, marked: &str) -> String {
        match &self.result {
            None => "Loading terminal history…".into(),
            Some(Err(message)) => message.clone(),
            Some(Ok(snapshot)) => {
                let coverage = if snapshot.truncated {
                    " · older rows omitted"
                } else {
                    ""
                };
                if let Some(search) = &self.search {
                    let found = if !search.query.is_empty() && search.hit.is_none() {
                        " · no matches"
                    } else {
                        ""
                    };
                    format!(
                        "Find: {}{marked}{found}{coverage}    Enter / Shift+Enter · Esc to live",
                        search.query
                    )
                } else if let Some(selected) = self.nav.selected_command {
                    let jumpable = jumpable_commands(snapshot);
                    let pos = jumpable
                        .iter()
                        .position(|&item| item == selected)
                        .map_or(1, |idx| idx + 1);
                    let notice = self
                        .nav
                        .notice
                        .as_deref()
                        .map_or(String::new(), |msg| format!(" · {msg}"));
                    format!(
                        "Command {pos}/{}{notice}{coverage}    [/] Prev/Next · c Copy · Esc to live",
                        jumpable.len().max(1)
                    )
                } else if let Some((row, label)) = &self.selected_mark {
                    let notice = self
                        .nav
                        .notice
                        .as_deref()
                        .map_or(String::new(), |msg| format!(" · {msg}"));
                    let mark_name = label
                        .as_deref()
                        .map(|s| corvid_core::layout::sanitize_for_terminal_display(s, Some(128)))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Mark line {}", row + 1));
                    format!("{mark_name}{notice}{coverage}    [/] Prev/Next · Esc to live")
                } else {
                    let notice = self
                        .nav
                        .notice
                        .as_deref()
                        .map_or(String::new(), |msg| format!(" · {msg}"));
                    let cmd_hint = if !jumpable_commands(snapshot).is_empty() {
                        " · [ Prev command · c Copy"
                    } else if !snapshot.marks.is_empty() {
                        " · [ Prev mark"
                    } else {
                        ""
                    };
                    format!(
                        "Terminal history{notice}{coverage}    Ctrl+] ? to find{cmd_hint} · Esc to live"
                    )
                }
            }
        }
    }

    pub(super) fn scroll(&mut self, delta: isize, height: usize) -> ScrollOutcome {
        let Some(snapshot) = self.result.as_ref().and_then(|result| result.as_ref().ok()) else {
            self.pending_back = self
                .pending_back
                .saturating_add_signed(delta.saturating_neg());
            return ScrollOutcome::Keep;
        };
        self.nav.scroll_by(snapshot, delta, height)
    }

    pub(super) fn at_bottom(&self, height: usize) -> bool {
        match &self.result {
            None => self.pending_back == 0,
            Some(Ok(_)) => self.nav.top >= self.last_top(height),
            Some(Err(_)) => true,
        }
    }

    pub(super) fn is_loaded(&self) -> bool {
        self.result.is_some()
    }

    fn snapshot(&self) -> Option<&TerminalHistory> {
        self.result.as_ref()?.as_ref().ok().map(Arc::as_ref)
    }

    pub(super) fn snapshot_arc(&self) -> Option<Arc<TerminalHistory>> {
        self.result.as_ref()?.as_ref().ok().cloned()
    }

    pub(super) fn top(&self, height: usize) -> usize {
        self.nav.top.min(self.last_top(height))
    }

    fn last_top(&self, height: usize) -> usize {
        self.snapshot()
            .map_or(0, |snapshot| HistoryNavigation::max_top(snapshot, height))
    }

    pub(super) fn screen(&self, grid: Grid) -> Option<(Screen, Option<CellRange>)> {
        let snapshot = self.snapshot()?;
        let rows = usize::from(grid.rows.get());
        let top = self.nav.top.min(self.last_top(rows));
        let cols = NonZeroU16::new(snapshot.columns as u16)?;
        let mut parser = Decoder::new(grid.rows, cols);
        for (row, line) in snapshot.lines.iter().skip(top).take(rows).enumerate() {
            parser.process(format!("\x1b]8;;\x1b\\\x1b[0m\x1b[{};1H", row + 1).as_bytes());
            let index = (top + row) as u32;
            let mut style_idx = snapshot.styles.partition_point(|change| change.row < index);
            let mut link_idx = snapshot.hyperlinks.partition_point(|link| link.row < index);
            let mut active_link_end: Option<usize> = None;
            let mut from = 0;
            loop {
                let next_style = snapshot
                    .styles
                    .get(style_idx)
                    .filter(|change| change.row == index)
                    .map(|change| change.offset as usize);
                let next_link_start = if active_link_end.is_none() {
                    snapshot
                        .hyperlinks
                        .get(link_idx)
                        .filter(|link| link.row == index)
                        .map(|link| link.start_offset as usize)
                } else {
                    None
                };
                let next_offset = [next_style, next_link_start, active_link_end]
                    .into_iter()
                    .flatten()
                    .min();
                let Some(offset) = next_offset else {
                    break;
                };
                if offset > from {
                    parser.process(&line.as_bytes()[from..offset]);
                    from = offset;
                }
                if active_link_end == Some(offset) {
                    parser.process(b"\x1b]8;;\x1b\\");
                    active_link_end = None;
                    link_idx += 1;
                }
                while let Some(change) = snapshot
                    .styles
                    .get(style_idx)
                    .filter(|change| change.row == index && change.offset as usize == offset)
                {
                    parser.process(format!("\x1b[{}m", change.sgr).as_bytes());
                    style_idx += 1;
                }
                if active_link_end.is_none()
                    && let Some(link) = snapshot
                        .hyperlinks
                        .get(link_idx)
                        .filter(|link| link.row == index && link.start_offset as usize == offset)
                {
                    let mut osc = String::from("\x1b]8;");
                    if let Some(id) = &link.id {
                        osc.push_str("id=");
                        osc.push_str(id);
                    }
                    osc.push(';');
                    osc.push_str(&link.uri);
                    osc.push_str("\x1b\\");
                    parser.process(osc.as_bytes());
                    active_link_end = Some(link.end_offset as usize);
                }
            }
            parser.process(&line.as_bytes()[from..]);
            if active_link_end.is_some() {
                parser.process(b"\x1b]8;;\x1b\\");
            }
        }
        parser.process(b"\x1b[?25l");
        let mut screen = parser.screen().clone();
        let visible_rows = rows.min(snapshot.lines.len().saturating_sub(top));
        for row in 0..visible_rows {
            if is_wrapped_row(snapshot, top + row) {
                screen.set_row_wrapped(row as u16, true);
            }
        }
        let hit = self
            .search
            .as_ref()
            .and_then(|search| search.hit)
            .and_then(|hit| hit_visible_range(snapshot, hit, top, rows));
        Some((screen, hit))
    }

    pub(super) fn edit_query(&mut self, text: Option<&str>) {
        let Some(search) = &mut self.search else {
            return;
        };
        if let Some(text) = text {
            let available = QUERY_LIMIT.saturating_sub(search.query.chars().count());
            search
                .query
                .extend(text.chars().filter(|ch| !ch.is_control()).take(available));
        } else {
            search.query.pop();
        }
        search.hit = None;
        self.find(true);
    }

    pub(super) fn find(&mut self, reverse: bool) {
        let Some(snapshot) = self.result.as_ref().and_then(|result| result.as_ref().ok()) else {
            return;
        };
        let Some(search) = self
            .search
            .as_mut()
            .filter(|search| !search.query.is_empty())
        else {
            return;
        };
        let query = search.query.as_str();
        let mut boundary = None;
        let mut closest = None;
        let mut joined = String::new();
        let mut row_ends = Vec::new();
        let mut row = 0;

        while row < snapshot.lines.len() {
            let first_row = row;
            let mut last_row = row;
            while last_row + 1 < snapshot.lines.len() && is_wrapped_row(snapshot, last_row) {
                last_row += 1;
            }
            row = last_row + 1;

            if first_row == last_row {
                for (byte, matched) in snapshot.lines[first_row].match_indices(query) {
                    let candidate = SearchHit {
                        start_row: first_row,
                        start_byte: byte,
                        end_row: first_row,
                        end_byte: byte + matched.len(),
                    };
                    record_search_candidate(
                        candidate,
                        search.hit,
                        reverse,
                        &mut boundary,
                        &mut closest,
                    );
                }
                continue;
            }

            join_logical_line(
                &snapshot.lines,
                first_row,
                last_row,
                &mut joined,
                &mut row_ends,
            );
            for (joined_start, matched) in joined.match_indices(query) {
                let candidate =
                    resolve_joined_hit(first_row, &row_ends, joined_start, matched.len());
                record_search_candidate(
                    candidate,
                    search.hit,
                    reverse,
                    &mut boundary,
                    &mut closest,
                );
            }
        }

        search.hit = closest.or(boundary);
        if let Some(hit) = search.hit {
            self.nav.top = hit.start_row.saturating_sub(2);
        }
    }
}

fn is_wrapped_row(snapshot: &TerminalHistory, row: usize) -> bool {
    u32::try_from(row)
        .ok()
        .is_some_and(|index| snapshot.wrapped_rows.binary_search(&index).is_ok())
}

fn hit_visible_range(
    snapshot: &TerminalHistory,
    hit: SearchHit,
    top: usize,
    rows: usize,
) -> Option<CellRange> {
    let start_line = snapshot.lines.get(hit.start_row)?;
    let end_line = snapshot.lines.get(hit.end_row)?;
    let start_col = columns(start_line.get(..hit.start_byte)?);
    let mut end_col = columns(end_line.get(..hit.end_byte)?);
    if hit.start_row == hit.end_row && end_col <= start_col {
        end_col = start_col.saturating_add(1);
    }
    let start = (hit.start_row, start_col);
    let end = (hit.end_row, end_col);
    let bottom = top.saturating_add(rows);
    if end <= (top, 0) || start >= (bottom, 0) {
        return None;
    }
    let vis_start = if start.0 < top {
        (0, 0)
    } else {
        ((start.0 - top) as u16, start.1)
    };
    let vis_end = if end.0 >= bottom {
        (rows as u16, 0)
    } else {
        ((end.0 - top) as u16, end.1)
    };
    (vis_start < vis_end).then_some(vis_start..vis_end)
}

fn join_logical_line(
    lines: &[String],
    first_row: usize,
    last_row: usize,
    joined: &mut String,
    row_ends: &mut Vec<usize>,
) {
    joined.clear();
    row_ends.clear();
    for line in &lines[first_row..=last_row] {
        joined.push_str(line);
        row_ends.push(joined.len());
    }
}

fn resolve_joined_hit(
    first_row: usize,
    row_ends: &[usize],
    joined_start: usize,
    matched_len: usize,
) -> SearchHit {
    let joined_end = joined_start + matched_len;
    let start_idx = row_ends.partition_point(|&end| end <= joined_start);
    let end_idx = row_ends.partition_point(|&end| end < joined_end);
    let start_base = start_idx.checked_sub(1).map_or(0, |prev| row_ends[prev]);
    let end_base = end_idx.checked_sub(1).map_or(0, |prev| row_ends[prev]);
    SearchHit {
        start_row: first_row + start_idx,
        start_byte: joined_start - start_base,
        end_row: first_row + end_idx,
        end_byte: joined_end - end_base,
    }
}

fn record_search_candidate(
    candidate: SearchHit,
    current: Option<SearchHit>,
    reverse: bool,
    boundary: &mut Option<SearchHit>,
    closest: &mut Option<SearchHit>,
) {
    if reverse {
        *boundary = Some(candidate);
        if current.is_none_or(|hit| candidate < hit) {
            *closest = Some(candidate);
        }
    } else {
        boundary.get_or_insert(candidate);
        if current.is_none_or(|hit| candidate > hit) {
            closest.get_or_insert(candidate);
        }
    }
}

fn decode_history_row(line: &str, cols: NonZeroU16) -> Screen {
    let mut parser = Decoder::new(NonZeroU16::new(1).unwrap(), cols);
    parser.process(line.as_bytes());
    parser.screen().clone()
}

pub(super) fn snap_cell(
    snapshot: &TerminalHistory,
    pos: HistoryPosition,
) -> Option<HistoryPosition> {
    if snapshot.lines.is_empty() {
        return None;
    }
    let cols = NonZeroU16::new(snapshot.columns.clamp(1, u32::from(u16::MAX)) as u16)?;
    let row = pos.0.min(snapshot.lines.len() - 1);
    let mut col = pos.1.min(cols.get() - 1);
    let screen = decode_history_row(&snapshot.lines[row], cols);
    if screen
        .cell(0, col)
        .is_some_and(ScreenCell::is_wide_continuation)
    {
        col = col.saturating_sub(1);
    }
    Some((row, col))
}

pub(super) fn selection_bounds(
    snapshot: &TerminalHistory,
    anchor: HistoryPosition,
    head: HistoryPosition,
) -> Option<(HistoryPosition, HistoryPosition)> {
    let cols = NonZeroU16::new(snapshot.columns.clamp(1, u32::from(u16::MAX)) as u16)?;
    let a = snap_cell(snapshot, anchor)?;
    let b = snap_cell(snapshot, head)?;
    let start = a.min(b);
    let end_inclusive = a.max(b);
    let end_screen = decode_history_row(&snapshot.lines[end_inclusive.0], cols);
    let wide = end_screen
        .cell(0, end_inclusive.1)
        .is_some_and(ScreenCell::is_wide);
    let end_exclusive = (end_inclusive.0, end_inclusive.1 + 1 + u16::from(wide));
    Some((start, end_exclusive))
}

pub(super) fn contents_between(
    snapshot: &TerminalHistory,
    start: HistoryPosition,
    end: HistoryPosition,
) -> String {
    let Some(cols) = NonZeroU16::new(snapshot.columns.clamp(1, u32::from(u16::MAX)) as u16) else {
        return String::new();
    };
    if snapshot.lines.is_empty() || start >= end {
        return String::new();
    }
    let first_row = start.0.min(snapshot.lines.len() - 1);
    let last_row = end.0.min(snapshot.lines.len() - 1);
    if first_row == last_row {
        let screen = decode_history_row(&snapshot.lines[first_row], cols);
        return screen.contents_between(0, start.1, 0, end.1);
    }
    let mut text = decode_history_row(&snapshot.lines[first_row], cols).contents_between(
        0,
        start.1,
        0,
        cols.get(),
    );
    if !is_wrapped_row(snapshot, first_row) {
        text.push('\n');
    }
    for row in (first_row + 1)..last_row {
        text.push_str(&snapshot.lines[row]);
        if !is_wrapped_row(snapshot, row) {
            text.push('\n');
        }
    }
    text.push_str(
        &decode_history_row(&snapshot.lines[last_row], cols).contents_between(0, 0, 0, end.1),
    );
    text
}

fn columns(text: &str) -> u16 {
    text.chars()
        .filter_map(UnicodeWidthChar::width)
        .sum::<usize>()
        .try_into()
        .unwrap_or(u16::MAX)
}

struct JumpTarget {
    row: usize,
    command: Option<usize>,
    mark_label: Option<String>,
}

fn jump_targets(history: &TerminalHistory) -> Vec<JumpTarget> {
    let mut targets = Vec::new();
    for cmd_idx in jumpable_commands(history) {
        if let Some(row) = history.commands[cmd_idx].prompt_row {
            targets.push(JumpTarget {
                row: row as usize,
                command: Some(cmd_idx),
                mark_label: None,
            });
        }
    }
    for mark in &history.marks {
        let row = mark.row as usize;
        if row < history.lines.len() && !targets.iter().any(|existing| existing.row == row) {
            targets.push(JumpTarget {
                row,
                command: None,
                mark_label: mark.label.clone(),
            });
        }
    }
    targets.sort_by_key(|target| target.row);
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_wheel_history_only_for_a_confirmed_shell_with_older_rows() {
        let mut snapshot = TerminalHistory {
            columns: 40,
            lines: (0..12).map(|row| row.to_string()).collect(),
            ..Default::default()
        };
        assert!(History::from_wheel(Ok(snapshot.clone()), 3, 4, true).is_none());
        snapshot.shell_foreground = true;
        assert!(History::from_wheel(Ok(snapshot.clone()), 3, 12, true).is_none());
        assert!(History::from_wheel(Ok(snapshot.clone()), 0, 4, true).is_none());
        let mut history = History::from_wheel(Ok(snapshot), 3, 4, true).unwrap();
        assert_eq!(history.nav.top, 5);
        assert_eq!(history.scroll(3, 4), ScrollOutcome::Keep);
        assert!(history.at_bottom(4));
        assert_eq!(history.scroll(1, 4), ScrollOutcome::ExitToLive);
    }

    #[test]
    fn inline_program_history_opens_with_colored_wide_text_but_alternate_history_does_not() {
        let mut snapshot = TerminalHistory {
            columns: 20,
            lines: vec!["한글 diff".into(), "next".into(), "last".into()],
            alternate_screen: Some(true),
            styles: vec![corvid_protocol::wire::HistoryStyle {
                row: 0,
                offset: 0,
                sgr: "31;4".into(),
            }],
            ..Default::default()
        };
        assert!(History::from_wheel(Ok(snapshot.clone()), 1, 2, false).is_none());
        snapshot.alternate_screen = Some(false);
        let mut history = History::from_wheel(Ok(snapshot), 1, 2, false).unwrap();
        assert!(history.wheel_browse);
        history.search = Some(Search::default());
        history.edit_query(Some("diff"));
        let (screen, hit) = history.screen(Grid::new(2, 20)).unwrap();
        assert_eq!(hit.unwrap(), (0, 5)..(0, 9));
        assert_eq!(
            screen.cell(0, 5).unwrap().style.fg,
            corvid_protocol::ansi_screen::Color::Indexed(1)
        );
        assert!(!screen.cell(0, 5).unwrap().style.underline.is_none());
        assert_eq!(
            screen.cell(1, 0).unwrap().style.fg,
            corvid_protocol::ansi_screen::Color::Default
        );
    }

    #[test]
    fn scrolls_by_the_entire_gesture_while_waiting_for_history() {
        let mut history = History::new(false);
        for delta in [-3, -5, -8, 2] {
            history.scroll(delta, 4);
        }
        history.loaded(
            Ok(TerminalHistory {
                columns: 20,
                lines: (0..80).map(|row| format!("row {row}")).collect(),
                ..Default::default()
            }),
            4,
        );
        assert_eq!(history.nav.top, 62);
        assert!(!history.at_bottom(4));
        history.scroll(13, 4);
        assert!(!history.at_bottom(4));
        history.scroll(1, 4);
        assert!(history.at_bottom(4));
        history.scroll(isize::MIN, 4);
        assert_eq!(
            history.screen(Grid::new(4, 20)).unwrap().0.contents(),
            "row 0\nrow 1\nrow 2\nrow 3"
        );
    }

    #[test]
    fn searches_snapshot_and_wraps_between_matches_after_wide_characters() {
        let mut history = History::new(true);
        history.loaded(
            Ok(TerminalHistory {
                lines: ["한글 hello", "earlier", "hello again", "latest"]
                    .map(str::to_owned)
                    .into(),
                columns: 30,
                ..Default::default()
            }),
            2,
        );
        history.edit_query(Some("hello"));
        assert_eq!(
            history.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 2,
                start_byte: 0,
                end_row: 2,
                end_byte: 5,
            })
        );
        history.find(false);
        let (_, hit) = history.screen(Grid::new(2, 30)).unwrap();
        assert_eq!(hit, Some((0, 5)..(0, 10)));
        history.find(true);
        assert_eq!(
            history.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 2,
                start_byte: 0,
                end_row: 2,
                end_byte: 5,
            })
        );
    }

    #[test]
    fn searches_across_soft_wrapped_rows_but_not_across_real_newlines() {
        let lines = vec!["/Users/dev/pro".to_owned(), "ject/corvid/rs".to_owned()];

        // Soft-wrapped logical line matches across row boundary and highlights both rows.
        let mut wrapped = History::new(true);
        wrapped.loaded(
            Ok(TerminalHistory {
                columns: 14,
                lines: lines.clone(),
                wrapped_rows: vec![0],
                ..Default::default()
            }),
            4,
        );
        wrapped.edit_query(Some("project/corvid"));
        assert_eq!(
            wrapped.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 0,
                start_byte: 11,
                end_row: 1,
                end_byte: 11,
            })
        );
        assert!(!wrapped.title("").contains("no matches"));
        let (_, hit) = wrapped.screen(Grid::new(4, 14)).unwrap();
        assert_eq!(hit, Some((0, 11)..(1, 11)));

        // Identical text separated by an actual newline must not match.
        let mut hard_newline = History::new(true);
        hard_newline.loaded(
            Ok(TerminalHistory {
                columns: 14,
                lines,
                wrapped_rows: Vec::new(),
                ..Default::default()
            }),
            4,
        );
        hard_newline.edit_query(Some("project/corvid"));
        assert_eq!(hard_newline.search.as_ref().unwrap().hit, None);
        assert!(hard_newline.title("").contains("no matches"));
        let (_, hit) = hard_newline.screen(Grid::new(4, 14)).unwrap();
        assert_eq!(hit, None);
    }

    #[test]
    fn clips_multi_row_wrapped_search_highlights_to_viewport() {
        let mut history = History::new(true);
        history.loaded(
            Ok(TerminalHistory {
                columns: 8,
                lines: vec![
                    "preface".into(),
                    "xxalpha_".into(),
                    "middle_1".into(),
                    "middle_2".into(),
                    "art_omga".into(),
                    "trailer".into(),
                    "footer!".into(),
                ],
                wrapped_rows: vec![1, 2, 3],
                ..Default::default()
            }),
            2,
        );
        history.edit_query(Some("alpha_middle_1middle_2art"));
        assert_eq!(
            history.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 1,
                start_byte: 2,
                end_row: 4,
                end_byte: 3,
            })
        );

        // Find placed top = 0; with height 2 only rows 0..2 are visible, clipping row 2+ at bottom.
        let (_, bottom_clipped) = history.screen(Grid::new(2, 8)).unwrap();
        assert_eq!(bottom_clipped, Some((1, 2)..(2, 0)));

        // Scroll to rows 2..4: match starts before row 2 and ends after row 3, so both ends clip.
        history.scroll(2, 2);
        assert_eq!(history.top(2), 2);
        let (_, middle_clipped) = history.screen(Grid::new(2, 8)).unwrap();
        assert_eq!(middle_clipped, Some((0, 0)..(2, 0)));

        // Scroll to rows 3..5: start clips at top (0, 0), end sits on visible row 1 col 3.
        history.scroll(1, 2);
        assert_eq!(history.top(2), 3);
        let (_, top_clipped) = history.screen(Grid::new(2, 8)).unwrap();
        assert_eq!(top_clipped, Some((0, 0)..(1, 3)));

        // Scroll below the match (rows 5..7) -> highlight is completely offscreen.
        history.scroll(2, 2);
        assert_eq!(history.top(2), 5);
        let (_, offscreen) = history.screen(Grid::new(2, 8)).unwrap();
        assert_eq!(offscreen, None);
    }

    #[test]
    fn handles_wrapped_wide_chars_edge_boundaries_empty_middle_rows_and_vt_round_trip() {
        // Real Ghostty VT screen wrapping a wide Korean char at the right edge into row 1.
        let mut vt =
            corvid_vt::TerminalScreen::new(corvid_core::Viewport::new(6, 4).unwrap()).unwrap();
        vt.process(b"abcde\xed\x95\x9cf_x").unwrap();
        let snapshot = vt.history().unwrap();
        assert_eq!(snapshot.wrapped_rows, vec![0]);

        let mut vt_history = History::new(true);
        vt_history.loaded(Ok(snapshot), 4);
        vt_history.edit_query(Some("de한f"));
        let expected_hit = SearchHit {
            start_row: 0,
            start_byte: 3,
            end_row: 1,
            end_byte: 4,
        };
        assert_eq!(vt_history.search.as_ref().unwrap().hit, Some(expected_hit));
        let (_, range) = vt_history.screen(Grid::new(4, 6)).unwrap();
        assert_eq!(range, Some((0, 3)..(1, 3)));

        // Match ending exactly at the edge of row 0 must stop at row 0 rather than spilling to row 1.
        vt_history.search = Some(Search::default());
        vt_history.edit_query(Some("abcde"));
        assert_eq!(
            vt_history.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 0,
                start_byte: 0,
                end_row: 0,
                end_byte: 5,
            })
        );
        let (_, edge_range) = vt_history.screen(Grid::new(4, 6)).unwrap();
        assert_eq!(edge_range, Some((0, 0)..(0, 5)));

        // Empty intermediate wrapped row resolves start/end byte offsets without panicking.
        let mut gapped = History::new(true);
        gapped.loaded(
            Ok(TerminalHistory {
                columns: 8,
                lines: vec!["foo".into(), String::new(), "bar".into()],
                wrapped_rows: vec![0, 1],
                ..Default::default()
            }),
            3,
        );
        gapped.edit_query(Some("foobar"));
        assert_eq!(
            gapped.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 0,
                start_byte: 0,
                end_row: 2,
                end_byte: 3,
            })
        );
        gapped.search = Some(Search::default());
        gapped.edit_query(Some("bar"));
        assert_eq!(
            gapped.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 2,
                start_byte: 0,
                end_row: 2,
                end_byte: 3,
            })
        );
    }

    #[test]
    fn cycles_forward_and_reverse_through_multiple_wrapped_and_single_row_hits() {
        let mut history = History::new(true);
        history.loaded(
            Ok(TerminalHistory {
                columns: 10,
                lines: vec!["ab__tok_ab".into(), "__tok_en".into(), "d__tok".into()],
                wrapped_rows: vec![0, 1],
                ..Default::default()
            }),
            3,
        );
        history.edit_query(Some("tok"));
        let hits = [
            SearchHit {
                start_row: 0,
                start_byte: 4,
                end_row: 0,
                end_byte: 7,
            },
            SearchHit {
                start_row: 1,
                start_byte: 2,
                end_row: 1,
                end_byte: 5,
            },
            SearchHit {
                start_row: 2,
                start_byte: 3,
                end_row: 2,
                end_byte: 6,
            },
        ];
        // Reverse initial find picks newest match.
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[2]));
        history.find(true);
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[1]));
        history.find(true);
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[0]));
        history.find(true);
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[2]));

        // Forward find wraps cleanly from newest -> oldest -> middle.
        history.find(false);
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[0]));
        history.find(false);
        assert_eq!(history.search.as_ref().unwrap().hit, Some(hits[1]));

        // Cross-row hit inside the same logical line ("tok_ab__tok") also cycles cleanly.
        history.search = Some(Search::default());
        history.edit_query(Some("ab__tok"));
        assert_eq!(
            history.search.as_ref().unwrap().hit,
            Some(SearchHit {
                start_row: 0,
                start_byte: 8,
                end_row: 1,
                end_byte: 5,
            })
        );
    }

    #[test]
    fn jumps_between_commands_and_copies_selected_output() {
        let mut history = History::new(false);
        history.loaded(
            Ok(TerminalHistory {
                columns: 40,
                lines: vec![
                    "$ echo one".into(),
                    "one".into(),
                    "$ echo two".into(),
                    "two".into(),
                    "$ ".into(),
                ],
                commands: vec![
                    corvid_protocol::wire::HistoryCommand {
                        prompt_row: Some(0),
                        output_start_row: Some(1),
                        output_end_row: Some(2),
                        finished: true,
                        ..Default::default()
                    },
                    corvid_protocol::wire::HistoryCommand {
                        prompt_row: Some(2),
                        output_start_row: Some(3),
                        output_end_row: Some(4),
                        finished: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            2,
        );
        assert!(history.jump_command(true, 2));
        assert_eq!(history.nav.selected_command, Some(1));
        assert_eq!(history.nav.top, 2);
        assert!(history.title("").contains("Command 2/2"));

        assert!(history.jump_command(true, 2));
        assert_eq!(history.nav.selected_command, Some(0));
        assert_eq!(history.nav.top, 0);
        assert_eq!(history.copy_command_output().unwrap().text, "one");

        assert!(!history.jump_command(true, 2));
        assert_eq!(history.nav.notice.as_deref(), Some("At oldest command"));
    }

    #[test]
    fn jumps_across_osc_1337_marks_and_annotations() {
        let mut history = History::new(false);
        history.loaded(
            Ok(TerminalHistory {
                columns: 40,
                lines: vec!["row0".into(), "row1".into(), "row2".into(), "row3".into()],
                marks: vec![
                    corvid_protocol::wire::HistoryMark {
                        row: 0,
                        label: None,
                    },
                    corvid_protocol::wire::HistoryMark {
                        row: 2,
                        label: Some("deploy".into()),
                    },
                ],
                ..Default::default()
            }),
            2,
        );
        assert!(history.title("").contains("[ Prev mark"));
        assert!(history.jump_command(true, 2));
        assert_eq!(history.nav.top, 2);
        assert!(history.title("").contains("deploy"));

        assert!(history.jump_command(true, 2));
        assert_eq!(history.nav.top, 0);
        assert!(history.title("").contains("Mark line 1"));

        assert!(!history.jump_command(true, 2));
        assert_eq!(history.nav.notice.as_deref(), Some("At oldest mark"));
    }

    #[test]
    fn screen_replays_hyperlinks_and_wrapped_rows() {
        let mut history = History::new(false);
        history.loaded(
            Ok(TerminalHistory {
                columns: 16,
                lines: vec!["https://example.".into(), "test/path".into()],
                wrapped_rows: vec![0],
                hyperlinks: vec![
                    corvid_protocol::wire::HistoryHyperlink {
                        row: 0,
                        start_offset: 0,
                        end_offset: 16,
                        uri: "https://example.test/path".into(),
                        id: None,
                    },
                    corvid_protocol::wire::HistoryHyperlink {
                        row: 1,
                        start_offset: 0,
                        end_offset: 9,
                        uri: "https://example.test/path".into(),
                        id: None,
                    },
                ],
                ..Default::default()
            }),
            2,
        );
        let (screen, _) = history.screen(Grid::new(2, 16)).unwrap();
        assert!(screen.row_wrapped(0));
        assert_eq!(
            screen
                .cell(0, 0)
                .unwrap()
                .hyperlink()
                .map(|l| l.uri.as_str()),
            Some("https://example.test/path")
        );
        assert_eq!(
            screen
                .cell(1, 3)
                .unwrap()
                .hyperlink()
                .map(|l| l.uri.as_str()),
            Some("https://example.test/path")
        );
    }

    #[test]
    fn extracts_history_selection_with_wide_cells_and_wrapped_rows() {
        let snapshot = TerminalHistory {
            columns: 8,
            lines: vec![
                "first".into(),
                "한글wrap".into(),
                "next".into(),
                "last!".into(),
            ],
            wrapped_rows: vec![1],
            ..Default::default()
        };
        // Forward selection across wide char continuation and soft-wrapped row
        let (start, end) = selection_bounds(&snapshot, (1, 1), (2, 2)).unwrap();
        assert_eq!(start, (1, 0));
        assert_eq!(end, (2, 3));
        assert_eq!(contents_between(&snapshot, start, end), "한글wrapnex");

        // Reverse selection across all rows
        let (start, end) = selection_bounds(&snapshot, (3, 3), (0, 1)).unwrap();
        assert_eq!(
            contents_between(&snapshot, start, end),
            "irst\n한글wrapnext\nlast"
        );
    }
}
