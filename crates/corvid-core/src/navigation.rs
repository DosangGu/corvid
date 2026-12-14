//! Workspace commands and spatial pane navigation shared by the presentations.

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
}
