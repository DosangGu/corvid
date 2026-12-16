//! Workspace commands and spatial pane navigation shared by the presentations.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

pub const MAX_RECENT_COMMANDS: usize = 32;
const MAX_RECENT_COMMAND_ID_BYTES: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandMatch {
    pub category_matches: Vec<Range<usize>>,
    pub label_matches: Vec<Range<usize>>,
    pub recent: bool,
    pub score: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedCommand<T> {
    pub item: T,
    pub matched: CommandMatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyHint {
    pub keys: &'static str,
    pub label: &'static str,
}

impl KeyHint {
    pub const fn new(keys: &'static str, label: &'static str) -> Self {
        Self { keys, label }
    }
}

const LEADER_HINTS: &[KeyHint] = &[
    KeyHint::new("w", "Workspaces"),
    KeyHint::new("t", "Tabs"),
    KeyHint::new("p", "Panes"),
    KeyHint::new("?", "Search"),
    KeyHint::new("Esc", "Cancel"),
];

const TAB_HINTS_CLOSE_REORDER_RENAME: &[KeyHint] = &[
    KeyHint::new("[/]", "Move"),
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("r", "Rename"),
    KeyHint::new("x", "Close"),
    KeyHint::new("Esc", "Exit"),
];

const TAB_HINTS_CLOSE_REORDER: &[KeyHint] = &[
    KeyHint::new("[/]", "Move"),
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("x", "Close"),
    KeyHint::new("Esc", "Exit"),
];

const TAB_HINTS_REORDER_RENAME: &[KeyHint] = &[
    KeyHint::new("[/]", "Move"),
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("r", "Rename"),
    KeyHint::new("Esc", "Exit"),
];

const TAB_HINTS_REORDER: &[KeyHint] = &[
    KeyHint::new("[/]", "Move"),
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("Esc", "Exit"),
];

const TAB_HINTS_CLOSE_RENAME: &[KeyHint] = &[
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("r", "Rename"),
    KeyHint::new("x", "Close"),
    KeyHint::new("Esc", "Cancel"),
];

const TAB_HINTS_CLOSE: &[KeyHint] = &[
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("x", "Close"),
    KeyHint::new("Esc", "Cancel"),
];

const TAB_HINTS_RENAME: &[KeyHint] = &[
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("r", "Rename"),
    KeyHint::new("Esc", "Cancel"),
];

const TAB_HINTS_BASIC: &[KeyHint] = &[
    KeyHint::new("←/→ h/l", "Preview"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("n", "New"),
    KeyHint::new("Esc", "Cancel"),
];

const PANE_HINTS_CLOSE: &[KeyHint] = &[
    KeyHint::new("←↓↑→ h/j/k/l", "Select"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("r", "Right"),
    KeyHint::new("d", "Down"),
    KeyHint::new("x", "Close"),
    KeyHint::new("Esc", "Cancel"),
];

const PANE_HINTS_BASIC: &[KeyHint] = &[
    KeyHint::new("←↓↑→ h/j/k/l", "Select"),
    KeyHint::new("Enter", "Focus"),
    KeyHint::new("r", "Right"),
    KeyHint::new("d", "Down"),
    KeyHint::new("Esc", "Cancel"),
];

const LAUNCHER_HINTS_SPLIT: &[KeyHint] = &[
    KeyHint::new("↑/↓", "Choose"),
    KeyHint::new("Enter", "New tab"),
    KeyHint::new("r", "Split right"),
    KeyHint::new("d", "Split down"),
    KeyHint::new("Esc", "Cancel"),
];

const LAUNCHER_HINTS_BASIC: &[KeyHint] = &[
    KeyHint::new("↑/↓", "Choose"),
    KeyHint::new("Enter", "New tab"),
    KeyHint::new("Esc", "Cancel"),
];

pub const fn leader_summary_hints() -> &'static [KeyHint] {
    LEADER_HINTS
}

pub const fn tab_mode_hints(
    can_close: bool,
    can_reorder: bool,
    can_rename: bool,
) -> &'static [KeyHint] {
    match (can_close, can_reorder, can_rename) {
        (true, true, true) => TAB_HINTS_CLOSE_REORDER_RENAME,
        (true, true, false) => TAB_HINTS_CLOSE_REORDER,
        (false, true, true) => TAB_HINTS_REORDER_RENAME,
        (false, true, false) => TAB_HINTS_REORDER,
        (true, false, true) => TAB_HINTS_CLOSE_RENAME,
        (true, false, false) => TAB_HINTS_CLOSE,
        (false, false, true) => TAB_HINTS_RENAME,
        (false, false, false) => TAB_HINTS_BASIC,
    }
}

pub const fn pane_mode_hints(can_close: bool) -> &'static [KeyHint] {
    if can_close {
        PANE_HINTS_CLOSE
    } else {
        PANE_HINTS_BASIC
    }
}

pub const fn launcher_hints(can_split: bool) -> &'static [KeyHint] {
    if can_split {
        LAUNCHER_HINTS_SPLIT
    } else {
        LAUNCHER_HINTS_BASIC
    }
}

pub fn format_hints(hints: &[KeyHint]) -> String {
    hints
        .iter()
        .map(|hint| format!("{} {}", hint.keys, hint.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

pub const fn tab_mode_hint(can_close: bool, can_reorder: bool, can_rename: bool) -> &'static str {
    match (can_close, can_reorder, can_rename) {
        (true, true, true) => {
            "Tabs · [/] Move · ←/→ h/l Preview · Enter Focus · n New · r Rename · x Close · Esc Exit"
        }
        (true, true, false) => {
            "Tabs · [/] Move · ←/→ h/l Preview · Enter Focus · n New · x Close · Esc Exit"
        }
        (false, true, true) => {
            "Tabs · [/] Move · ←/→ h/l Preview · Enter Focus · n New · r Rename · Esc Exit"
        }
        (false, true, false) => {
            "Tabs · [/] Move · ←/→ h/l Preview · Enter Focus · n New · Esc Exit"
        }
        (true, false, true) => {
            "Tabs · ←/→ h/l Preview · Enter Focus · n New · r Rename · x Close · Esc Cancel"
        }
        (true, false, false) => {
            "Tabs · ←/→ h/l Preview · Enter Focus · n New · x Close · Esc Cancel"
        }
        (false, false, true) => {
            "Tabs · ←/→ h/l Preview · Enter Focus · n New · r Rename · Esc Cancel"
        }
        (false, false, false) => "Tabs · ←/→ h/l Preview · Enter Focus · n New · Esc Cancel",
    }
}

pub const fn pane_mode_hint(can_close: bool) -> &'static str {
    if can_close {
        "←↓↑→ h/j/k/l · Enter Focus · r Right · d Down · x Close · Esc Cancel"
    } else {
        "←↓↑→ h/j/k/l · Enter Focus · r Right · d Down · Esc Cancel"
    }
}

pub const fn launcher_hint(can_split: bool) -> &'static str {
    if can_split {
        "↑/↓ Choose · Enter New tab · r Split right · d Split down · Esc Cancel"
    } else {
        "↑/↓ Choose · Enter New tab · Esc Cancel"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceCommand {
    Workspaces,
    Tabs,
    Panes,
    Commands,
    Detach,
}

impl WorkspaceCommand {
    pub const ALL: [Self; 5] = [
        Self::Workspaces,
        Self::Tabs,
        Self::Panes,
        Self::Commands,
        Self::Detach,
    ];

    pub const fn key(self) -> char {
        match self {
            Self::Workspaces => 'w',
            Self::Tabs => 't',
            Self::Panes => 'p',
            Self::Commands => '?',
            Self::Detach => 'd',
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Workspaces => "Switch workspace",
            Self::Tabs => "Tabs",
            Self::Panes => "Panes",
            Self::Commands => "Search commands",
            Self::Detach => "Detach (keep terminals running)",
        }
    }

    pub fn from_key(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.key() == key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const UNIT: Self = Self {
        x: 0,
        y: 0,
        width: 32768,
        height: 32768,
    };

    pub fn split(self, axis: crate::layout::Axis, index: usize, len: usize) -> Self {
        let range = |size: u16| {
            let boundary = |index| (usize::from(size) * index / len) as u16;
            let start = boundary(index);
            (start, boundary(index + 1) - start)
        };
        match axis {
            crate::layout::Axis::Horizontal => {
                let (offset, width) = range(self.width);
                Self {
                    x: self.x + offset,
                    width,
                    ..self
                }
            }
            crate::layout::Axis::Vertical => {
                let (offset, height) = range(self.height);
                Self {
                    y: self.y + offset,
                    height,
                    ..self
                }
            }
        }
    }

    pub fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x && x - self.x < self.width && y >= self.y && y - self.y < self.height
    }

    fn coordinates(self, direction: Direction) -> (i32, i32, i32, i32) {
        let x = i32::from(self.x);
        let y = i32::from(self.y);
        let right = x + i32::from(self.width);
        let bottom = y + i32::from(self.height);
        match direction {
            Direction::Right => (x, right, y, bottom),
            Direction::Left => (-right, -x, y, bottom),
            Direction::Down => (y, bottom, x, right),
            Direction::Up => (-bottom, -y, x, right),
        }
    }

    pub fn neighbor<T: Eq>(
        panes: &[(T, Self)],
        current: &T,
        direction: Direction,
    ) -> Option<usize> {
        let (_, origin) = panes.iter().find(|(pane, _)| pane == current)?;
        let (_, edge, top, bottom) = origin.coordinates(direction);
        panes
            .iter()
            .enumerate()
            .filter_map(|(index, (_, candidate))| {
                let (near, _, start, end) = candidate.coordinates(direction);
                let overlap = bottom.min(end) - top.max(start);
                (near >= edge && overlap > 0)
                    .then_some(((near - edge, (top + bottom).abs_diff(start + end)), index))
            })
            .min()
            .map(|(_, index)| index)
    }
}

fn valid_recent_command_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_RECENT_COMMAND_ID_BYTES && !id.chars().any(char::is_control)
}

pub fn sanitize_recent_commands(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut cleaned = Vec::new();
    for id in ids {
        if valid_recent_command_id(&id) && seen.insert(id.clone()) {
            cleaned.push(id);
            if cleaned.len() == MAX_RECENT_COMMANDS {
                break;
            }
        }
    }
    cleaned
}

pub fn record_recent_command(recent: &mut Vec<String>, id: &str) -> bool {
    if !valid_recent_command_id(id) || recent.first().is_some_and(|first| first == id) {
        return false;
    }
    recent.retain(|existing| existing != id);
    recent.insert(0, id.to_owned());
    recent.truncate(MAX_RECENT_COMMANDS);
    true
}

pub fn match_command(query: &str, category: &str, label: &str) -> Option<CommandMatch> {
    let query = query.trim();
    if query.is_empty() {
        return Some(CommandMatch::default());
    }
    let query_lower = query.to_lowercase();
    let label_match = fuzzy_match(&query_lower, label).map(|(score, label_matches)| CommandMatch {
        category_matches: Vec::new(),
        label_matches,
        recent: false,
        score: score + 100,
    });
    if category.is_empty() {
        return label_match;
    }
    let full = format!("{category}: {label}");
    let full_match = fuzzy_match(&query_lower, &full).map(|(score, ranges)| {
        let (category_matches, label_matches) =
            split_category_label_ranges(category.len(), &ranges);
        CommandMatch {
            category_matches,
            label_matches,
            recent: false,
            score,
        }
    });
    match (label_match, full_match) {
        (Some(label_matched), Some(full_matched)) => {
            if label_matched.score >= full_matched.score {
                Some(label_matched)
            } else {
                Some(full_matched)
            }
        }
        (Some(matched), None) | (None, Some(matched)) => Some(matched),
        (None, None) => None,
    }
}

pub fn rank_commands<T>(
    items: Vec<T>,
    query: &str,
    recent: &[String],
    mut id_fn: impl FnMut(&T) -> Cow<'_, str>,
    mut category_fn: impl FnMut(&T) -> &str,
    mut label_fn: impl FnMut(&T) -> &str,
) -> Vec<RankedCommand<T>> {
    struct Entry<T> {
        recency: usize,
        category_lower: String,
        label_lower: String,
        category: String,
        label: String,
        order: usize,
        item: T,
        matched: CommandMatch,
    }

    let query = query.trim();
    let mut ranked: Vec<Entry<T>> = items
        .into_iter()
        .enumerate()
        .filter_map(|(order, item)| {
            let category = category_fn(&item);
            let label = label_fn(&item);
            let mut matched = match_command(query, category, label)?;
            let id = id_fn(&item);
            let recency = recent
                .iter()
                .position(|existing| existing == id.as_ref())
                .unwrap_or(usize::MAX);
            matched.recent = recency != usize::MAX;
            Some(Entry {
                recency,
                category_lower: category.to_lowercase(),
                label_lower: label.to_lowercase(),
                category: category.to_owned(),
                label: label.to_owned(),
                order,
                item,
                matched,
            })
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.matched
            .score
            .cmp(&a.matched.score)
            .then_with(|| a.recency.cmp(&b.recency))
            .then_with(|| a.category_lower.cmp(&b.category_lower))
            .then_with(|| a.label_lower.cmp(&b.label_lower))
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.order.cmp(&b.order))
    });

    ranked
        .into_iter()
        .map(|entry| RankedCommand {
            item: entry.item,
            matched: entry.matched,
        })
        .collect()
}

fn split_category_label_ranges(
    category_len: usize,
    ranges: &[Range<usize>],
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let label_start = category_len + 2;
    let mut cat_ranges = Vec::new();
    let mut label_ranges = Vec::new();
    for range in ranges {
        if range.start < category_len {
            let end = range.end.min(category_len);
            if range.start < end {
                cat_ranges.push(range.start..end);
            }
        }
        if range.end > label_start {
            let start = range.start.max(label_start) - label_start;
            let end = range.end - label_start;
            if start < end {
                label_ranges.push(start..end);
            }
        }
    }
    (merge_ranges(cat_ranges), merge_ranges(label_ranges))
}

fn fuzzy_match(query_lower: &str, target: &str) -> Option<(i32, Vec<Range<usize>>)> {
    let mut lowered = String::with_capacity(target.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(target.chars().count());
    let mut lowered_char_bytes: Vec<usize> = Vec::with_capacity(target.chars().count() + 1);
    for (byte_start, ch) in target.char_indices() {
        let byte_end = byte_start + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            lowered_char_bytes.push(lowered.len());
            lowered.push(lower_ch);
            byte_map.push((byte_start, byte_end));
        }
    }
    lowered_char_bytes.push(lowered.len());

    let query_char_len = query_lower.chars().count();
    let lowered_char_len = byte_map.len();
    if lowered.starts_with(query_lower) {
        let score = 1000 - (lowered_char_len as i32 - query_char_len as i32).min(200);
        let ranges = if query_char_len == 0 {
            Vec::new()
        } else {
            merge_ranges(
                byte_map[..query_char_len]
                    .iter()
                    .copied()
                    .map(|(start, end)| start..end)
                    .collect(),
            )
        };
        return Some((score, ranges));
    }

    let mut best_substring: Option<(i32, usize, usize)> = None;
    for (char_idx, &lower_byte_pos) in lowered_char_bytes[..lowered_char_len].iter().enumerate() {
        if !lowered[lower_byte_pos..].starts_with(query_lower) {
            continue;
        }
        let boundary = char_idx == 0
            || lowered[..lower_byte_pos]
                .chars()
                .next_back()
                .is_some_and(|ch| !ch.is_alphanumeric());
        let score = if boundary { 700 } else { 500 } - (char_idx as i32).min(150);
        if best_substring
            .as_ref()
            .is_none_or(|(best_score, ..)| score > *best_score)
        {
            best_substring = Some((score, char_idx, char_idx + query_char_len));
        }
    }
    if let Some((score, start_char, end_char)) = best_substring {
        let ranges = merge_ranges(
            byte_map[start_char..end_char]
                .iter()
                .copied()
                .map(|(start, end)| start..end)
                .collect(),
        );
        return Some((score, ranges));
    }

    let query_chars: Vec<char> = query_lower
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if query_chars.is_empty() {
        return Some((0, Vec::new()));
    }

    let mut qi = 0;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    let mut prev_alnum = false;
    let mut matched = Vec::with_capacity(query_chars.len());
    for (idx, ch) in lowered.chars().enumerate() {
        let is_alnum = ch.is_alphanumeric();
        if qi < query_chars.len() && ch == query_chars[qi] {
            if prev_match == Some(idx.saturating_sub(1)) {
                score += 25;
            } else if !prev_alnum {
                score += 20;
            }
            if let Some(prev) = prev_match {
                score -= ((idx - prev - 1) as i32 * 2).min(20);
            } else {
                score -= (idx as i32).min(30);
            }
            score += 10;
            prev_match = Some(idx);
            matched.push(byte_map[idx].0..byte_map[idx].1);
            qi += 1;
        }
        prev_alnum = is_alnum;
    }
    (qi == query_chars.len()).then(|| (score, merge_ranges(matched)))
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.start >= range.end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Axis;

    #[test]
    fn picks_adjacent_panes_in_a_nested_layout() {
        let left = Rect::UNIT.split(Axis::Horizontal, 0, 2);
        let right = Rect::UNIT.split(Axis::Horizontal, 1, 2);
        let panes = [
            ("left", left),
            ("top", right.split(Axis::Vertical, 0, 2)),
            ("bottom", right.split(Axis::Vertical, 1, 2)),
        ];
        assert_eq!(Rect::neighbor(&panes, &"left", Direction::Right), Some(1));
        assert_eq!(Rect::neighbor(&panes, &"top", Direction::Down), Some(2));
        assert_eq!(Rect::neighbor(&panes, &"bottom", Direction::Left), Some(0));
        assert_eq!(Rect::neighbor(&panes, &"bottom", Direction::Down), None);
    }

    #[test]
    fn structured_hints_format_consistently() {
        assert_eq!(
            format_hints(leader_summary_hints()),
            "w Workspaces · t Tabs · p Panes · ? Search · Esc Cancel"
        );
        assert_eq!(
            format_hints(tab_mode_hints(true, true, true)),
            "[/] Move · ←/→ h/l Preview · Enter Focus · n New · r Rename · x Close · Esc Exit"
        );
        assert_eq!(
            format_hints(tab_mode_hints(true, true, false)),
            "[/] Move · ←/→ h/l Preview · Enter Focus · n New · x Close · Esc Exit"
        );
        assert_eq!(
            format_hints(tab_mode_hints(false, true, false)),
            "[/] Move · ←/→ h/l Preview · Enter Focus · n New · Esc Exit"
        );
        assert_eq!(
            format_hints(tab_mode_hints(true, false, true)),
            "←/→ h/l Preview · Enter Focus · n New · r Rename · x Close · Esc Cancel"
        );
        assert_eq!(
            format_hints(tab_mode_hints(true, false, false)),
            "←/→ h/l Preview · Enter Focus · n New · x Close · Esc Cancel"
        );
        assert_eq!(
            format_hints(tab_mode_hints(false, false, false)),
            "←/→ h/l Preview · Enter Focus · n New · Esc Cancel"
        );
        assert_eq!(
            format_hints(pane_mode_hints(true)),
            "←↓↑→ h/j/k/l Select · Enter Focus · r Right · d Down · x Close · Esc Cancel"
        );
        assert_eq!(
            format_hints(pane_mode_hints(false)),
            "←↓↑→ h/j/k/l Select · Enter Focus · r Right · d Down · Esc Cancel"
        );
        assert_eq!(
            format_hints(launcher_hints(true)),
            "↑/↓ Choose · Enter New tab · r Split right · d Split down · Esc Cancel"
        );
        assert_eq!(
            format_hints(launcher_hints(false)),
            "↑/↓ Choose · Enter New tab · Esc Cancel"
        );
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestCommand {
        id: &'static str,
        category: &'static str,
        label: &'static str,
    }

    fn assert_valid_ranges(text: &str, ranges: &[Range<usize>]) {
        let mut prev_end = 0;
        for range in ranges {
            assert!(range.start < range.end, "empty or inverted range {range:?}");
            assert!(
                range.start >= prev_end,
                "unsorted or overlapping range {range:?} after {prev_end}"
            );
            assert!(text.is_char_boundary(range.start));
            assert!(text.is_char_boundary(range.end));
            prev_end = range.end;
        }
    }

    #[test]
    fn rank_commands_sorts_mru_first_then_alphabetically_by_category_and_label() {
        let items = vec![
            TestCommand {
                id: "ws-new",
                category: "Workspace",
                label: "New workspace",
            },
            TestCommand {
                id: "tab-rename",
                category: "Tab",
                label: "Rename tab",
            },
            TestCommand {
                id: "app-settings",
                category: "App",
                label: "Settings",
            },
            TestCommand {
                id: "app-plugins",
                category: "app",
                label: "plugins",
            },
            TestCommand {
                id: "deck-agents",
                category: "Agent Deck",
                label: "Agents",
            },
        ];

        let recent = vec!["ws-new".to_owned(), "tab-rename".to_owned()];
        let ranked = rank_commands(
            items.clone(),
            "",
            &recent,
            |cmd| Cow::Borrowed(cmd.id),
            |cmd| cmd.category,
            |cmd| cmd.label,
        );
        let ids: Vec<_> = ranked.iter().map(|entry| entry.item.id).collect();
        assert_eq!(
            ids,
            vec![
                "ws-new",
                "tab-rename",
                "deck-agents",
                "app-plugins",
                "app-settings",
            ]
        );
        assert!(ranked[0].matched.recent);
        assert!(ranked[1].matched.recent);
        assert!(!ranked[2].matched.recent);
        assert!(!ranked[3].matched.recent);
        assert!(!ranked[4].matched.recent);

        // Fuzzy score outranks MRU, while MRU breaks ties over alphabetical order.
        let filtered = rank_commands(
            items,
            "s",
            &["ws-new".to_owned()],
            |cmd| Cow::Borrowed(cmd.id),
            |cmd| cmd.category,
            |cmd| cmd.label,
        );
        assert_eq!(filtered[0].item.id, "app-settings");
    }

    #[test]
    fn match_command_returns_valid_highlight_ranges_across_ascii_and_unicode() {
        let matched = match_command("set", "App", "Settings").unwrap();
        assert!(matched.score > 1000);
        assert!(matched.category_matches.is_empty());
        assert_eq!(matched.label_matches, vec![0..3]);
        assert_valid_ranges("App", &matched.category_matches);
        assert_valid_ranges("Settings", &matched.label_matches);

        let matched = match_command("history", "Terminal", "Browse terminal history").unwrap();
        assert!(matched.category_matches.is_empty());
        assert_eq!(matched.label_matches, vec![16..23]);
        assert_valid_ranges("Browse terminal history", &matched.label_matches);

        let matched = match_command("adag", "Agent Deck", "Agents").unwrap();
        assert_eq!(matched.category_matches, vec![0..1, 6..7]);
        assert_eq!(matched.label_matches, vec![0..2]);
        assert_valid_ranges("Agent Deck", &matched.category_matches);
        assert_valid_ranges("Agents", &matched.label_matches);

        // Multi-byte Korean and case-expanding Unicode ('İ' -> "i\u{307}", 'ß' -> "ss").
        let matched = match_command("검색", "탭", "탭 검색하기").unwrap();
        assert!(matched.category_matches.is_empty());
        assert_valid_ranges("탭 검색하기", &matched.label_matches);
        assert_eq!(&"탭 검색하기"[matched.label_matches[0].clone()], "검색");

        let matched = match_command("i", "App", "İstanbul").unwrap();
        assert!(matched.category_matches.is_empty());
        assert_valid_ranges("İstanbul", &matched.label_matches);
        assert_eq!(&"İstanbul"[matched.label_matches[0].clone()], "İ");

        let matched = match_command("ist", "App", "İstanbul").unwrap();
        assert!(matched.category_matches.is_empty());
        assert_valid_ranges("İstanbul", &matched.label_matches);
        assert_eq!(&"İstanbul"[matched.label_matches[0].clone()], "İst");
    }

    #[test]
    fn recent_command_helpers_deduplicate_sanitize_and_cap() {
        let mut raw = vec![
            String::new(),
            "bad\nid".to_owned(),
            "x".repeat(MAX_RECENT_COMMAND_ID_BYTES + 1),
            "first".to_owned(),
            "second".to_owned(),
            "first".to_owned(),
        ];
        for i in 0..MAX_RECENT_COMMANDS {
            raw.push(format!("cmd-{i}"));
        }
        let sanitized = sanitize_recent_commands(raw);
        assert_eq!(sanitized.len(), MAX_RECENT_COMMANDS);
        assert_eq!(sanitized[0], "first");
        assert_eq!(sanitized[1], "second");
        assert!(
            !sanitized
                .iter()
                .any(|id| id.is_empty() || id.contains('\n'))
        );

        let mut recent = vec!["a".to_owned(), "b".to_owned()];
        assert!(!record_recent_command(&mut recent, ""));
        assert!(!record_recent_command(&mut recent, "bad\x1b"));
        assert!(!record_recent_command(
            &mut recent,
            &"x".repeat(MAX_RECENT_COMMAND_ID_BYTES + 1)
        ));
        assert!(!record_recent_command(&mut recent, "a"));
        assert!(record_recent_command(&mut recent, "b"));
        assert_eq!(recent, vec!["b", "a"]);

        for i in 0..40 {
            assert!(record_recent_command(&mut recent, &format!("extra-{i}")));
        }
        assert_eq!(recent.len(), MAX_RECENT_COMMANDS);
        assert_eq!(recent[0], "extra-39");
    }
}
