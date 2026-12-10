use std::ops::Range;
use std::sync::OnceLock;

use corvid_protocol::ansi_screen::{Hyperlink, Screen};
use url::Url;

use crate::terminal_session::Grid;

const MAX_CELLS: usize = 4096;
const MAX_BYTES: usize = 8192;
type Position = (u16, u16);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkTarget {
    External(String),
    LocalFile {
        uri: String,
        display: String,
    },
    RemoteFile {
        uri: String,
        host: Option<String>,
        path: String,
    },
}

impl LinkTarget {
    pub(super) fn preview_label(&self) -> String {
        match self {
            Self::External(url) => url.clone(),
            Self::LocalFile { display, .. } => display.clone(),
            Self::RemoteFile { host, path, .. } => match host {
                Some(host) => format!("remote ({host}): {path}"),
                None => format!("remote: {path}"),
            },
        }
    }

    pub(super) fn is_remote_file(&self) -> bool {
        matches!(self, Self::RemoteFile { .. })
    }
}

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

fn is_auto_linkified(visible_text: &str, uri: &str) -> bool {
    visible_text == uri
        || Url::parse(visible_text)
            .ok()
            .zip(Url::parse(uri).ok())
            .is_some_and(|(visible, explicit)| visible == explicit)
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

fn classify_explicit_uri(raw: &str, remote_host: Option<&str>) -> Option<LinkTarget> {
    if has_unsafe_uri_chars(raw) {
        return None;
    }
    let (_, target) = raw.split_once(':')?;
    let uri = Url::parse(raw).ok()?;
    match uri.scheme() {
        "http" | "https" | "vscode"
            if target
                .strip_prefix("//")
                .is_some_and(|host| !host.starts_with('/'))
                && uri.host_str().is_some() =>
        {
            Some(LinkTarget::External(uri.into()))
        }
        "mailto" if !uri.path().is_empty() && !target.starts_with('/') => {
            Some(LinkTarget::External(uri.into()))
        }
        "file" => {
            let path = decode_file_uri_path(&uri);
            if path.is_empty() || has_unsafe_path_chars(&path) {
                return None;
            }
            if let Some(remote) = remote_host {
                let host = uri
                    .host_str()
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned)
                    .or_else(|| Some(remote.to_owned()));
                if host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                return Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host,
                    path,
                });
            }
            let has_double_slash_path = target
                .strip_prefix("//")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, after_first_slash)| after_first_slash.starts_with('/'));
            if target.starts_with("////")
                || has_double_slash_path
                || uri.path().starts_with("//")
                || path.starts_with("//")
                || path.starts_with("\\\\")
            {
                let trimmed = path.trim_start_matches('/').trim_start_matches('\\');
                let unc_host = trimmed
                    .split(['/', '\\'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if unc_host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                return Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host: unc_host,
                    path,
                });
            }
            if is_local_file_host(uri.host_str()) {
                Some(LinkTarget::LocalFile {
                    uri: uri.into(),
                    display: path,
                })
            } else {
                let host = uri.host_str().map(str::to_owned);
                if host.as_deref().is_some_and(has_unsafe_path_chars) {
                    return None;
                }
                Some(LinkTarget::RemoteFile {
                    uri: uri.into(),
                    host,
                    path,
                })
            }
        }
        _ => None,
    }
}

fn is_local_file_host(host: Option<&str>) -> bool {
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return true;
    };
    let host = host.trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    static LOCAL_HOST: OnceLock<Option<String>> = OnceLock::new();
    let local = LOCAL_HOST.get_or_init(|| {
        #[cfg(unix)]
        {
            std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().trim_end_matches('.').to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let output = std::process::Command::new("hostname").output().ok()?;
                    output.status.success().then_some(())?;
                    std::str::from_utf8(&output.stdout)
                        .ok()
                        .map(|s| s.trim().trim_end_matches('.').to_owned())
                        .filter(|s| !s.is_empty())
                })
        }
        #[cfg(not(unix))]
        {
            std::env::var("COMPUTERNAME")
                .ok()
                .map(|s| s.trim().trim_end_matches('.').to_owned())
                .filter(|s| !s.is_empty())
        }
    });
    local
        .as_deref()
        .is_some_and(|local| host.eq_ignore_ascii_case(local))
}

fn decode_file_uri_path(uri: &Url) -> String {
    if let Ok(path) = uri.to_file_path() {
        return path.to_string_lossy().into_owned();
    }
    percent_decode_lossy(uri.path())
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn has_unsafe_path_chars(text: &str) -> bool {
    text.chars().any(is_unsafe_display_char)
}

fn has_unsafe_uri_chars(text: &str) -> bool {
    text.chars()
        .any(|ch| ch == '\\' || is_unsafe_display_char(ch))
}

fn is_unsafe_display_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn is_scheme_prefix_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.' | '_')
}

fn scheme_start_before(token: &str, colon: usize) -> Option<usize> {
    let prefix = &token.as_bytes()[..colon];
    let after = &token[colon + 1..];
    let scheme_len = if after.starts_with("//") {
        ["https", "http", "vscode"]
            .into_iter()
            .find(|scheme| {
                prefix
                    .len()
                    .checked_sub(scheme.len())
                    .is_some_and(|start| prefix[start..].eq_ignore_ascii_case(scheme.as_bytes()))
            })?
            .len()
    } else if prefix
        .len()
        .checked_sub("mailto".len())
        .is_some_and(|start| prefix[start..].eq_ignore_ascii_case(b"mailto"))
    {
        "mailto".len()
    } else {
        return None;
    };
    let start = colon - scheme_len;
    token[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_scheme_prefix_char(ch))
        .then_some(start)
}

fn parse(token: &str, clicked_byte: usize) -> Option<(String, Range<usize>)> {
    for (colon, _) in token.match_indices(':') {
        let Some(scheme_start) = scheme_start_before(token, colon) else {
            continue;
        };
        if scheme_start > clicked_byte {
            break;
        }
        let candidate = trim_end(&token[scheme_start..]);
        let bytes = scheme_start..scheme_start + candidate.len();
        if !bytes.contains(&clicked_byte) || has_unsafe_uri_chars(candidate) {
            continue;
        }
        let Some((_, target)) = candidate.split_once(':') else {
            continue;
        };
        let Ok(uri) = Url::parse(candidate) else {
            continue;
        };
        let valid = match uri.scheme() {
            "http" | "https" | "vscode" => {
                target
                    .strip_prefix("//")
                    .is_some_and(|host| !host.starts_with('/'))
                    && uri.host_str().is_some()
            }
            "mailto" => !uri.path().is_empty() && !target.starts_with('/'),
            _ => false,
        };
        if valid {
            return Some((uri.into(), bytes));
        }
    }
    None
}

fn trim_end(text: &str) -> &str {
    let mut balance = [0_i32; 3];
    let mut end = text.len();
    for (index, ch) in text.bytes().enumerate() {
        let (bracket, change) = match ch {
            b'(' => (0, 1),
            b')' => (0, -1),
            b'[' => (1, 1),
            b']' => (1, -1),
            b'{' => (2, 1),
            b'}' => (2, -1),
            _ => continue,
        };
        balance[bracket] += change;
        if balance[bracket] < 0 {
            end = index;
            break;
        }
    }
    text[..end].trim_end_matches([
        '.', ',', ';', ':', '!', '?', '。', '、', '，', '；', '：', '！', '？',
    ])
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
    fn rejects_unsupported_or_malformed_uris() {
        for text in [
            "javascript:alert(1)",
            "file:///tmp/readme",
            "https:///example.test",
            "https://invalid\\example.test",
            "https://%broken",
            "mailto:",
            "vscode:///file",
        ] {
            assert_eq!(parse(text, 1), None, "{text}");
        }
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
            }
        );
        let remote = at(&display, grid, false, Some("prod-box"), (0, 2)).unwrap();
        assert_eq!(
            remote.target,
            LinkTarget::RemoteFile {
                uri: "file:///tmp/src/main.rs".into(),
                host: Some("prod-box".into()),
                path: "/tmp/src/main.rs".into(),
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
}
