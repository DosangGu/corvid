use std::ops::Range;
use std::sync::{Arc, Weak};

use corvid_protocol::ansi_screen::{Hyperlink, Screen};
use gpui::{Bounds, Context, Pixels, Point};

use super::link_policy::{LinkTarget, classify_explicit_uri, is_auto_linkified, parse, trim_end};
use super::mouse::hit_cell;
use super::{CellPosition, CellRange, DisplayedScreen, TerminalView};
use crate::terminal::paint::Metrics;
use crate::terminal::session::Grid;

const MAX_CELLS: usize = 4096;
const MAX_BYTES: usize = 8192;
type Position = (u16, u16);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub target: LinkTarget,
    pub spans: Vec<Range<Position>>,
    pub explicit: bool,
}

pub(super) fn at(
    screen: &Screen,
    grid: Grid,
    _history: bool,
    remote_host: Option<&str>,
    mut click: Position,
) -> Option<Link> {
    let (rows, cols) = screen.size();
    let visible = LinkCells {
        screen,
        rows: rows.min(grid.rows).get(),
        cols: cols.min(grid.cols).get(),
    };
    if click.0 >= visible.rows || click.1 >= visible.cols {
        return None;
    }
    if screen.cell(click.0, click.1)?.is_wide_continuation() {
        click.1 = click.1.checked_sub(1)?;
    }
    let cell = screen.cell(click.0, click.1)?;
    if let Some(hyperlink) = cell.hyperlink() {
        return explicit_link(&visible, hyperlink, remote_host, click);
    }

    let clicked = cell.contents();
    if is_boundary(clicked) {
        return None;
    }
    let mut budget = Budget {
        cells: MAX_CELLS - 1,
        bytes: MAX_BYTES - clicked.len(),
    };
    let left = visible.scan(click, Direction::Left, &mut budget)?;
    let clicked_byte = MAX_BYTES - budget.bytes - clicked.len();
    let right = visible.scan(click, Direction::Right, &mut budget)?;
    let pieces = left
        .iter()
        .rev()
        .copied()
        .chain(std::iter::once((click, clicked)))
        .chain(right.iter().copied());
    let mut token = String::with_capacity(MAX_BYTES - budget.bytes);
    for (_, contents) in pieces.clone() {
        token.push_str(contents);
    }
    let (url, bytes) = parse(&token, clicked_byte)?;
    let mut offset = 0;
    let mut start = None;
    for (position, contents) in pieces {
        if bytes.contains(&offset) {
            start.get_or_insert(position);
        }
        offset += contents.len();
        if offset >= bytes.end {
            let (row, col) = position;
            let width = 1 + u16::from(screen.cell(row, col)?.is_wide());
            return Some(Link {
                target: LinkTarget::External(url),
                spans: split_row_spans(start?, (row, col + width), visible.cols),
                explicit: false,
            });
        }
    }
    None
}

fn explicit_link(
    visible: &LinkCells<'_>,
    hyperlink: &Hyperlink,
    remote_host: Option<&str>,
    click: Position,
) -> Option<Link> {
    let spans = explicit_spans(visible, hyperlink, click);
    let mut visible_text = String::new();
    let mut pieces = Vec::new();
    let mut clicked_byte = None;
    for range in &spans {
        let row = range.start.0;
        let mut col = range.start.1;
        while col < range.end.1 {
            let Some(cell) = visible.screen.cell(row, col) else {
                break;
            };
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let width = 1 + u16::from(cell.is_wide());
            if (row, col) == click {
                clicked_byte = Some(visible_text.len());
            }
            let contents = cell.contents();
            visible_text.push_str(contents);
            pieces.push(((row, col), width, contents));
            col += width;
        }
    }

    let is_http = visible_text
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || visible_text
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    if is_http && is_auto_linkified(&visible_text, &hyperlink.uri) {
        let before_boundary = visible_text
            .char_indices()
            .find_map(|(index, ch)| is_boundary_char(ch).then_some(&visible_text[..index]))
            .unwrap_or(&visible_text);
        let trimmed = trim_end(before_boundary);
        if trimmed.len() < visible_text.len() {
            let clicked_byte = clicked_byte?;
            if clicked_byte >= trimmed.len() {
                return None;
            }
            let target = classify_explicit_uri(trimmed, remote_host)?;
            let mut trimmed_spans: Vec<Range<Position>> = Vec::new();
            let mut offset = 0;
            for (pos, width, contents) in pieces {
                if offset >= trimmed.len() {
                    break;
                }
                let end = (pos.0, pos.1 + width);
                if let Some(last) = trimmed_spans.last_mut()
                    && last.end == pos
                {
                    last.end = end;
                } else {
                    trimmed_spans.push(pos..end);
                }
                offset += contents.len();
            }
            return Some(Link {
                target,
                spans: trimmed_spans,
                explicit: true,
            });
        }
    }

    let target = classify_explicit_uri(&hyperlink.uri, remote_host)?;
    Some(Link {
        target,
        spans,
        explicit: true,
    })
}

fn explicit_spans(
    visible: &LinkCells<'_>,
    hyperlink: &Hyperlink,
    click: Position,
) -> Vec<Range<Position>> {
    if hyperlink.id.is_some() {
        let mut spans = Vec::new();
        for row in 0..visible.rows {
            let mut start: Option<u16> = None;
            let mut col = 0;
            while col < visible.cols {
                let Some(cell) = visible.screen.cell(row, col) else {
                    break;
                };
                if cell.is_wide_continuation() {
                    col += 1;
                    continue;
                }
                let width = 1 + u16::from(cell.is_wide());
                let matches = cell.hyperlink().is_some_and(|other| other == hyperlink);
                if matches {
                    start.get_or_insert(col);
                } else if let Some(begin) = start.take() {
                    spans.push((row, begin)..(row, col));
                }
                col += width;
            }
            if let Some(begin) = start {
                spans.push((row, begin)..(row, visible.cols));
            }
        }
        return spans;
    }

    let matches = |pos: Position| {
        visible
            .screen
            .cell(pos.0, pos.1)
            .and_then(|cell| cell.hyperlink())
            .is_some_and(|other| other.id.is_none() && other.uri == hyperlink.uri)
    };
    let mut start = click;
    let mut steps = 0;
    while steps < MAX_CELLS {
        let Next::Cell(mut prev) = visible.next(start, Direction::Left) else {
            break;
        };
        if visible
            .screen
            .cell(prev.0, prev.1)
            .is_some_and(|cell| cell.is_wide_continuation())
        {
            let Some(lead) = prev.1.checked_sub(1) else {
                break;
            };
            prev.1 = lead;
        }
        if !matches(prev) {
            break;
        }
        start = prev;
        steps += 1;
    }

    let mut end_cell = click;
    steps = 0;
    while steps < MAX_CELLS {
        let width = visible
            .screen
            .cell(end_cell.0, end_cell.1)
            .map_or(1, |cell| 1 + u16::from(cell.is_wide()));
        let probe = (end_cell.0, end_cell.1 + width - 1);
        let Next::Cell(next) = visible.next(probe, Direction::Right) else {
            break;
        };
        if !matches(next) {
            break;
        }
        end_cell = next;
        steps += 1;
    }
    let width = visible
        .screen
        .cell(end_cell.0, end_cell.1)
        .map_or(1, |cell| 1 + u16::from(cell.is_wide()));
    split_row_spans(start, (end_cell.0, end_cell.1 + width), visible.cols)
}

fn split_row_spans(start: Position, end: Position, cols: u16) -> Vec<Range<Position>> {
    if start.0 == end.0 {
        return vec![start..end];
    }
    let mut spans = Vec::with_capacity(usize::from(end.0 - start.0 + 1));
    for row in start.0..=end.0 {
        let from = if row == start.0 { start.1 } else { 0 };
        let to = if row == end.0 { end.1 } else { cols };
        if to > from {
            spans.push((row, from)..(row, to));
        }
    }
    spans
}

struct Budget {
    cells: usize,
    bytes: usize,
}

struct LinkCells<'a> {
    screen: &'a Screen,
    rows: u16,
    cols: u16,
}

#[derive(Clone, Copy)]
enum Direction {
    Left,
    Right,
}

enum Next {
    Cell(Position),
    Boundary,
    Clipped,
}

impl<'a> LinkCells<'a> {
    fn scan(
        &self,
        mut position: Position,
        direction: Direction,
        budget: &mut Budget,
    ) -> Option<Vec<(Position, &'a str)>> {
        let mut pieces = Vec::new();
        loop {
            position = match self.next(position, direction) {
                Next::Cell(position) => position,
                Next::Boundary => return Some(pieces),
                Next::Clipped => return None,
            };
            budget.cells = budget.cells.checked_sub(1)?;
            let cell = self.screen.cell(position.0, position.1)?;
            if cell.is_wide_continuation() {
                continue;
            }
            if cell.hyperlink().is_some() {
                return Some(pieces);
            }
            let contents = cell.contents();
            if is_boundary(contents) {
                return Some(pieces);
            }
            budget.bytes = budget.bytes.checked_sub(contents.len())?;
            pieces.push((position, contents));
        }
    }

    fn next(&self, (row, col): Position, direction: Direction) -> Next {
        let full_width = self.screen.size().1.get() == self.cols;
        match direction {
            Direction::Left if col > 0 => Next::Cell((row, col - 1)),
            Direction::Left if row > 0 && self.screen.row_wrapped(row - 1) => {
                if full_width {
                    Next::Cell((row - 1, self.cols - 1))
                } else {
                    Next::Clipped
                }
            }
            Direction::Left => Next::Boundary,
            Direction::Right if col + 1 < self.cols => Next::Cell((row, col + 1)),
            Direction::Right if !full_width => Next::Clipped,
            Direction::Right if !self.screen.row_wrapped(row) => Next::Boundary,
            Direction::Right if row + 1 < self.rows => Next::Cell((row + 1, 0)),
            Direction::Right => Next::Clipped,
        }
    }
}

fn is_boundary(contents: &str) -> bool {
    contents.is_empty() || contents.chars().next().is_some_and(is_boundary_char)
}

fn is_boundary_char(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '\''
                | '\u{0060}'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '（'
                | '）'
                | '［'
                | '］'
                | '｛'
                | '｝'
                | '「'
                | '」'
                | '『'
                | '』'
                | '【'
                | '】'
                | '《'
                | '》'
                | '〈'
                | '〉'
                | '〔'
                | '〕'
                | '\u{2500}'..='\u{257F}'
        )
}

pub(super) struct LinkHover {
    screen: Weak<Screen>,
    grid: Grid,
    remote_host: Option<String>,
    cell: CellPosition,
    pub(super) link: Option<Link>,
}

impl LinkHover {
    pub(super) fn update(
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
        let link = at(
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

impl TerminalView {
    pub(super) fn clear_link_hover(&self, cx: &mut Context<Self>) {
        if self
            .link_hover
            .borrow_mut()
            .take()
            .is_some_and(|hover| hover.link.is_some())
        {
            cx.notify();
        }
    }

    pub(super) fn hovered_link(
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

    pub(super) fn current_hovered_link(&self) -> Option<Link> {
        self.selection
            .as_ref()
            .is_none_or(|selection| !selection.is_dragging())
            .then(|| {
                self.link_hover
                    .borrow()
                    .as_ref()
                    .and_then(|hover| hover.link.as_ref())
                    .cloned()
            })
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(grid: Grid, text: &str) -> Screen {
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(text.as_bytes());
        parser.screen().clone()
    }

    fn url_at(screen: &Screen, grid: Grid, history: bool, cell: Position) -> Option<String> {
        at(screen, grid, history, None, cell).map(|link| match link.target {
            LinkTarget::External(url) | LinkTarget::LocalFile { uri: url, .. } => url,
            LinkTarget::RemoteFile { uri, .. } => uri,
        })
    }

    #[test]
    fn reports_visible_cells_for_wrapped_wide_links_without_surrounding_punctuation() {
        let grid = Grid::new(4, 16);
        let display = screen(grid, "[go](https://example.test/한글).");
        assert!(display.row_wrapped(0));
        let link = at(&display, grid, false, None, (1, 13)).unwrap();
        assert_eq!(
            link.target,
            LinkTarget::External("https://example.test/%ED%95%9C%EA%B8%80".into())
        );
        assert_eq!(link.spans, vec![(0, 5)..(0, 16), (1, 0)..(1, 14)]);
        assert!(!link.explicit);
    }

    #[test]
    fn opens_the_url_under_the_click_and_keeps_balanced_punctuation() {
        let grid = Grid::new(3, 100);
        let display = screen(
            grid,
            "한 [go](https://example.test/a_(b)), <https://other.test/>.",
        );
        assert_eq!(
            url_at(&display, grid, false, (0, 13)).as_deref(),
            Some("https://example.test/a_(b)")
        );
        assert_eq!(
            url_at(&display, grid, false, (0, 45)).as_deref(),
            Some("https://other.test/")
        );
        for col in [1, 3, 34, 35] {
            assert_eq!(at(&display, grid, false, None, (0, col)), None);
        }
    }

    #[test]
    fn stops_at_an_unmatched_closing_parenthesis_before_adjacent_text() {
        let grid = Grid::new(3, 100);
        let url = "https://example.test/a_(b)";
        for suffix in [")", ")입니다", ").(see next)"] {
            let display = screen(grid, &format!("({url}{suffix}"));
            assert_eq!(url_at(&display, grid, false, (0, 12)).as_deref(), Some(url));
            assert_eq!(
                at(&display, grid, false, None, (0, url.len() as u16 + 1)),
                None
            );
        }
    }

    #[test]
    fn follows_only_confirmed_soft_wraps_within_the_view() {
        let grid = Grid::new(4, 16);
        let display = screen(grid, "https://example.test/path ");
        assert!(display.row_wrapped(0));
        for history in [false, true] {
            for click in [(0, 8), (1, 4)] {
                assert_eq!(
                    url_at(&display, grid, history, click).as_deref(),
                    Some("https://example.test/path")
                );
            }
        }
        assert_eq!(at(&display, Grid::new(4, 12), false, None, (0, 8)), None);

        let display = screen(grid, "https://e.test/a\r\nsecond");
        assert_eq!(
            url_at(&display, grid, false, (0, 8)).as_deref(),
            Some("https://e.test/a")
        );
        assert_eq!(at(&display, grid, false, None, (1, 4)), None);
    }

    #[test]
    fn handles_wide_paths_and_registered_app_uris() {
        let grid = Grid::new(4, 80);
        let display = screen(
            grid,
            "https://example.test/한글\r\nmailto:hi@example.test\r\nvscode://file/home/dev/foo.rs:42",
        );
        assert_eq!(
            url_at(&display, grid, true, (0, 22)).as_deref(),
            Some("https://example.test/%ED%95%9C%EA%B8%80")
        );
        assert_eq!(
            url_at(&display, grid, true, (1, 3)).as_deref(),
            Some("mailto:hi@example.test")
        );
        assert_eq!(
            url_at(&display, grid, true, (2, 12)).as_deref(),
            Some("vscode://file/home/dev/foo.rs:42")
        );
    }

    #[test]
    fn rejects_candidates_exceeding_either_scan_limit() {
        let grid = Grid::new(64, 120);
        for suffix in ["a".repeat(MAX_CELLS), "€".repeat(MAX_BYTES / 3)] {
            let display = screen(grid, &format!("https://example.test/{suffix} "));
            for click in [(0, 12), (10, 10)] {
                assert_eq!(at(&display, grid, false, None, click), None);
            }
        }
    }

    #[test]
    fn prefers_explicit_osc8_over_visible_text_and_handles_grouped_ids() {
        let grid = Grid::new(4, 30);
        let display = screen(
            grid,
            "\x1b]8;id=g1;https://actual.test/path\x1b\\https://visible.test\x1b]8;;\x1b\\ gap \x1b]8;id=g1;https://actual.test/path\x1b\\more\x1b]8;;\x1b\\",
        );
        let link = at(&display, grid, false, None, (0, 4)).unwrap();
        assert!(link.explicit);
        assert_eq!(
            link.target,
            LinkTarget::External("https://actual.test/path".into())
        );
        assert_eq!(link.spans, vec![(0, 0)..(0, 20), (0, 25)..(0, 29)]);
    }

    #[test]
    fn distinguishes_local_and_remote_file_osc8_links_and_blocks_unsafe_schemes() {
        let grid = Grid::new(3, 60);
        let display = screen(
            grid,
            "\x1b]8;;file:///tmp/src/main.rs\x1b\\src/main.rs\x1b]8;;\x1b\\ \x1b]8;;javascript:alert(1)\x1b\\https://safe.test\x1b]8;;\x1b\\",
        );
        let local = at(&display, grid, false, None, (0, 2)).unwrap();
        assert_eq!(
            local.target,
            LinkTarget::LocalFile {
                uri: "file:///tmp/src/main.rs".into(),
                display: "/tmp/src/main.rs".into(),
                anchor: None,
            }
        );
        let remote = at(&display, grid, false, Some("prod-box"), (0, 2)).unwrap();
        assert_eq!(
            remote.target,
            LinkTarget::RemoteFile {
                uri: "file:///tmp/src/main.rs".into(),
                host: Some("prod-box".into()),
                path: "/tmp/src/main.rs".into(),
                anchor: None,
                is_unc: false,
            }
        );
        assert_eq!(at(&display, grid, false, None, (0, 15)), None);
    }

    #[test]
    fn rejects_decoded_control_and_bidi_chars_in_file_links_but_allows_unicode() {
        let grid = Grid::new(2, 80);
        for encoded in [
            "file:///tmp/line%0Anext.txt",
            "file:///tmp/line%0Dnext.txt",
            "file:///tmp/nul%00byte.txt",
            "file:///tmp/esc%1Bseq.txt",
            "file:///tmp/bidi%E2%80%AEtxt.rs",
            "file://remote-host/tmp/bidi%E2%80%AEtxt.rs",
        ] {
            let display = screen(grid, &format!("\x1b]8;;{encoded}\x1b\\open\x1b]8;;\x1b\\"));
            assert_eq!(at(&display, grid, false, None, (0, 1)), None, "{encoded}");
            assert_eq!(
                at(&display, grid, false, Some("prod-box"), (0, 1)),
                None,
                "{encoded}"
            );
        }

        let unicode = screen(
            grid,
            "\x1b]8;;file:///tmp/%ED%95%9C%EA%B8%80/caf%C3%A9.txt\x1b\\open\x1b]8;;\x1b\\",
        );
        let remote = at(&unicode, grid, false, Some("prod-box"), (0, 1)).unwrap();
        assert_eq!(
            remote.target,
            LinkTarget::RemoteFile {
                uri: "file:///tmp/%ED%95%9C%EA%B8%80/caf%C3%A9.txt".into(),
                host: Some("prod-box".into()),
                path: "/tmp/한글/café.txt".into(),
                anchor: None,
                is_unc: false,
            }
        );
        let local = at(&unicode, grid, false, None, (0, 1)).unwrap();
        assert_eq!(local.target.preview_label(), "/tmp/한글/café.txt");
    }

    #[test]
    fn detects_urls_inside_prefixed_parenthesized_and_markdown_tokens() {
        let grid = Grid::new(3, 100);
        let display = screen(
            grid,
            "PR #1887(https://example.test/org/repo/pull/1887)의 C",
        );
        let link = at(&display, grid, false, None, (0, 12)).unwrap();
        assert_eq!(
            link.target,
            LinkTarget::External("https://example.test/org/repo/pull/1887".into())
        );
        assert_eq!(link.spans, vec![(0, 9)..(0, 48)]);
        assert!(!link.explicit);
        for col in [3, 8, 48, 49] {
            assert_eq!(at(&display, grid, false, None, (0, col)), None);
        }

        let md_space = screen(grid, "[PR #1887](https://example.test/pull/1887)의");
        assert_eq!(
            url_at(&md_space, grid, false, (0, 15)).as_deref(),
            Some("https://example.test/pull/1887")
        );
        assert_eq!(at(&md_space, grid, false, None, (0, 41)), None);

        let wrapped_md = screen(grid, "([docs](https://example.test/a_(b)))");
        assert_eq!(
            url_at(&wrapped_md, grid, false, (0, 12)).as_deref(),
            Some("https://example.test/a_(b)")
        );
        assert_eq!(at(&wrapped_md, grid, false, None, (0, 34)), None);
    }

    #[test]
    fn handles_key_value_multiple_links_nested_urls_and_invalid_prefixes() {
        let grid = Grid::new(3, 100);
        let kv = screen(grid, "url=https://example.test/a");
        assert_eq!(
            url_at(&kv, grid, false, (0, 8)).as_deref(),
            Some("https://example.test/a")
        );
        assert_eq!(at(&kv, grid, false, None, (0, 2)), None);

        let colon = screen(grid, "참고:https://example.test/a");
        assert_eq!(
            url_at(&colon, grid, false, (0, 8)).as_deref(),
            Some("https://example.test/a")
        );
        assert_eq!(at(&colon, grid, false, None, (0, 4)), None);

        let multi = screen(grid, "[a](https://a.test),[b](https://b.test)");
        assert_eq!(
            url_at(&multi, grid, false, (0, 6)).as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(
            url_at(&multi, grid, false, (0, 26)).as_deref(),
            Some("https://b.test/")
        );

        let nested = screen(
            grid,
            "https://web.archive.org/web/2026/https://example.test/a",
        );
        assert_eq!(
            url_at(&nested, grid, false, (0, 40)).as_deref(),
            Some("https://web.archive.org/web/2026/https://example.test/a")
        );

        for invalid in [
            "nothttps://example.test/a",
            "x-https://example.test/a",
            "my_http://example.test/a",
            "foo.https://example.test/a",
        ] {
            assert_eq!(parse(invalid, invalid.len() - 1), None, "{invalid}");
        }
    }

    #[test]
    fn stops_at_fullwidth_cjk_brackets_punctuation_and_box_drawing_borders() {
        let grid = Grid::new(3, 100);
        let fullwidth = screen(grid, "PR #1887（https://example.test/pull/1887）의");
        assert_eq!(
            url_at(&fullwidth, grid, false, (0, 15)).as_deref(),
            Some("https://example.test/pull/1887")
        );
        for col in [8, 40] {
            assert_eq!(at(&fullwidth, grid, false, None, (0, col)), None);
        }

        let boxed = screen(grid, "│(https://example.test/path)│");
        assert_eq!(
            url_at(&boxed, grid, false, (0, 10)).as_deref(),
            Some("https://example.test/path")
        );
        for col in [0, 1, 27, 28] {
            assert_eq!(at(&boxed, grid, false, None, (0, col)), None);
        }

        let cjk_punct = screen(grid, "https://example.test/path。");
        assert_eq!(
            url_at(&cjk_punct, grid, false, (0, 10)).as_deref(),
            Some("https://example.test/path")
        );
        assert_eq!(at(&cjk_punct, grid, false, None, (0, 25)), None);
    }

    #[test]
    fn trims_auto_linkified_osc8_hyperlinks_but_preserves_labeled_links() {
        let grid = Grid::new(3, 100);
        for uri in [
            "https://example.test/pull/1887)의",
            "https://example.test/pull/1887)%EC%9D%98",
        ] {
            let display = screen(
                grid,
                &format!(
                    "PR #1887(\x1b]8;;{uri}\x1b\\https://example.test/pull/1887)의\x1b]8;;\x1b\\ C"
                ),
            );
            let link = at(&display, grid, false, None, (0, 12)).unwrap();
            assert!(link.explicit);
            assert_eq!(
                link.target,
                LinkTarget::External("https://example.test/pull/1887".into())
            );
            assert_eq!(link.spans, vec![(0, 9)..(0, 39)]);
            for col in [39, 40] {
                assert_eq!(at(&display, grid, false, None, (0, col)), None);
            }
        }

        let wrap_grid = Grid::new(4, 24);
        let wrapped = screen(
            wrap_grid,
            "(\x1b]8;;https://example.test/pull/1887)의\x1b\\https://example.test/pull/1887)의\x1b]8;;\x1b\\",
        );
        assert!(wrapped.row_wrapped(0));
        for click in [(0, 5), (1, 3)] {
            let link = at(&wrapped, wrap_grid, false, None, click).unwrap();
            assert_eq!(
                link.target,
                LinkTarget::External("https://example.test/pull/1887".into())
            );
            assert_eq!(link.spans, vec![(0, 1)..(0, 24), (1, 0)..(1, 7)]);
        }
        for click in [(1, 7), (1, 8)] {
            assert_eq!(at(&wrapped, wrap_grid, false, None, click), None);
        }

        let balanced = screen(
            grid,
            "\x1b]8;;https://example.test/a_(b)\x1b\\https://example.test/a_(b)\x1b]8;;\x1b\\",
        );
        assert_eq!(
            url_at(&balanced, grid, false, (0, 10)).as_deref(),
            Some("https://example.test/a_(b)")
        );

        let labeled = screen(
            grid,
            "\x1b]8;;https://example.test/raw)ok\x1b\\open link\x1b]8;;\x1b\\",
        );
        assert_eq!(
            url_at(&labeled, grid, false, (0, 2)).as_deref(),
            Some("https://example.test/raw)ok")
        );
    }

    #[test]
    fn classifies_four_slash_unc_file_uris_as_remote_file() {
        let grid = Grid::new(2, 80);
        let unc = screen(
            grid,
            "\x1b]8;;file:////attacker.example.com/share/payload.exe\x1b\\unc\x1b]8;;\x1b\\",
        );
        let link = at(&unc, grid, false, None, (0, 1)).unwrap();
        assert!(link.target.is_remote_file());
        assert!(matches!(
            link.target,
            LinkTarget::RemoteFile {
                host: Some(ref host),
                ..
            } if host == "attacker.example.com"
        ));

        let unc_localhost = screen(
            grid,
            "\x1b]8;;file://localhost//share/secret\x1b\\unc2\x1b]8;;\x1b\\",
        );
        let link2 = at(&unc_localhost, grid, false, None, (0, 1)).unwrap();
        assert!(link2.target.is_remote_file());

        let local_empty_host = screen(
            grid,
            "\x1b]8;;file:///tmp/local.txt\x1b\\local1\x1b]8;;\x1b\\",
        );
        let link3 = at(&local_empty_host, grid, false, None, (0, 1)).unwrap();
        assert!(matches!(link3.target, LinkTarget::LocalFile { .. }));

        let local_localhost = screen(
            grid,
            "\x1b]8;;file://localhost/tmp/local.txt\x1b\\local2\x1b]8;;\x1b\\",
        );
        let link4 = at(&local_localhost, grid, false, None, (0, 1)).unwrap();
        assert!(matches!(link4.target, LinkTarget::LocalFile { .. }));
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
    fn resolves_wrapped_links_on_cup_decoded_screens_via_wrapped_rows() {
        let grid = Grid::new(3, 16);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"\x1b[1;1Hhttps://example.\x1b[2;1Htest/wrapped/url");
        assert!(!parser.screen().row_wrapped(0));

        parser.set_wrapped_rows(&[0]);
        assert!(parser.screen().row_wrapped(0));
        assert_eq!(
            url_at(parser.screen(), grid, false, (0, 4)).as_deref(),
            Some("https://example.test/wrapped/url")
        );
        assert_eq!(
            url_at(parser.screen(), grid, false, (1, 8)).as_deref(),
            Some("https://example.test/wrapped/url")
        );

        parser.set_wrapped_rows(&[]);
        assert!(!parser.screen().row_wrapped(0));
        assert_eq!(
            url_at(parser.screen(), grid, false, (0, 4)).as_deref(),
            Some("https://example/")
        );
        assert_eq!(url_at(parser.screen(), grid, false, (1, 8)), None);
    }

    #[test]
    fn stops_plain_text_url_scan_at_osc8_hyperlink_boundaries() {
        let grid = Grid::new(3, 80);

        let after_osc8 = screen(
            grid,
            "\x1b]8;;https://example.test/pull/1887\x1b\\https://example.test/pull/1887\x1b]8;;\x1b\\에서",
        );
        let explicit = at(&after_osc8, grid, false, None, (0, 4)).unwrap();
        assert!(explicit.explicit);
        assert_eq!(
            explicit.target,
            LinkTarget::External("https://example.test/pull/1887".into())
        );
        assert_eq!(explicit.spans, vec![(0, 0)..(0, 30)]);
        for col in [30, 31, 32, 33] {
            assert_eq!(at(&after_osc8, grid, false, None, (0, col)), None);
        }

        let before_osc8 = screen(
            grid,
            "https://example.test/a\x1b]8;;https://other.test\x1b\\suffix\x1b]8;;\x1b\\",
        );
        let plain = at(&before_osc8, grid, false, None, (0, 4)).unwrap();
        assert!(!plain.explicit);
        assert_eq!(
            plain.target,
            LinkTarget::External("https://example.test/a".into())
        );
        assert_eq!(plain.spans, vec![(0, 0)..(0, 22)]);
        let suffix = at(&before_osc8, grid, false, None, (0, 22)).unwrap();
        assert!(suffix.explicit);
        assert_eq!(
            suffix.target,
            LinkTarget::External("https://other.test/".into())
        );
        assert_eq!(suffix.spans, vec![(0, 22)..(0, 28)]);

        let blocked = screen(
            grid,
            "\x1b]8;;javascript:alert(1)\x1b\\https://safe.test\x1b]8;;\x1b\\tail",
        );
        for col in [4, 17, 20] {
            assert_eq!(at(&blocked, grid, false, None, (0, col)), None);
        }

        let wrap_grid = Grid::new(4, 16);
        let wrapped = screen(
            wrap_grid,
            "\x1b]8;;https://example.test/ab\x1b\\https://example.test/ab\x1b]8;;\x1b\\에서",
        );
        assert!(wrapped.row_wrapped(0));
        for click in [(0, 4), (1, 3)] {
            let link = at(&wrapped, wrap_grid, false, None, click).unwrap();
            assert!(link.explicit);
            assert_eq!(
                link.target,
                LinkTarget::External("https://example.test/ab".into())
            );
            assert_eq!(link.spans, vec![(0, 0)..(0, 16), (1, 0)..(1, 7)]);
        }
        for click in [(1, 7), (1, 8), (1, 9), (1, 10)] {
            assert_eq!(at(&wrapped, wrap_grid, false, None, click), None);
        }

        let wide_end = screen(
            grid,
            "\x1b]8;;https://example.test/한글\x1b\\https://example.test/한글\x1b]8;;\x1b\\에서",
        );
        for col in [4, 23] {
            let link = at(&wide_end, grid, false, None, (0, col)).unwrap();
            assert!(link.explicit);
            assert_eq!(
                link.target,
                LinkTarget::External("https://example.test/%ED%95%9C%EA%B8%80".into())
            );
            assert_eq!(link.spans, vec![(0, 0)..(0, 25)]);
        }
        for col in [25, 26, 27, 28] {
            assert_eq!(at(&wide_end, grid, false, None, (0, col)), None);
        }
    }
}
