use corvid_core::Viewport;
use corvid_core::layout::{Layout, Location, Workspace};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::keys::InputMode;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TuiViewport {
    pub(crate) outer: Viewport,
    pub(crate) status_bar: bool,
    pub(crate) cell_width_px: u32,
    pub(crate) cell_height_px: u32,
}

impl TuiViewport {
    pub(crate) fn content(self) -> Viewport {
        let available = match self.status_row() {
            Some(row) => Viewport::new(self.outer.cols.get(), row - 1)
                .expect("status row leaves at least two content rows"),
            None => self.outer,
        };
        available.fit_screen()
    }

    pub(in crate::terminal) fn status_row(self) -> Option<u16> {
        let rows = self.outer.rows.get();
        (self.status_bar && rows > 2).then_some(rows)
    }
}

#[expect(clippy::too_many_arguments)]
pub(in crate::terminal) fn line(
    layout: &Layout,
    location: Location,
    cols: u16,
    mode: InputMode,
    pane: Option<&str>,
    host_outdated: bool,
    exited: bool,
    palette_shortcut: Option<&str>,
) -> String {
    let width = usize::from(cols - 1);
    let passthrough_help = palette_shortcut
        .filter(|hint| !hint.is_empty())
        .map_or_else(
            || " | Ctrl-] commands".to_owned(),
            |hint| format!(" | {hint} commands"),
        );
    let passthrough_help_short = palette_shortcut
        .filter(|hint| !hint.is_empty())
        .map(|hint| format!(" | {hint}"));
    let (style, title, help_owned, help_short) = match mode {
        InputMode::Passthrough if exited => (
            "\x1b[0;33m",
            "CORVID",
            " | Ctrl-] p x close".to_owned(),
            None,
        ),
        InputMode::Passthrough => (
            "\x1b[0;2m",
            "CORVID",
            passthrough_help,
            passthrough_help_short,
        ),
        InputMode::Command => (
            "\x1b[0;1m",
            "CORVID CMD",
            " | ? all commands · Esc return".to_owned(),
            None,
        ),
    };
    let title = clip(title, width);
    let mut text = format!("{style}\x1b[2K{title}");
    let mut remaining = width - title.len();
    let help = if remaining >= help_owned.width() + 24 {
        help_owned.as_str()
    } else if let Some(short) = help_short.as_deref()
        && remaining >= short.width() + 18
    {
        short
    } else {
        ""
    };
    remaining -= help.width();
    let legacy_badge = if host_outdated {
        if remaining >= 42 {
            " [legacy host · Ctrl-] R]"
        } else if remaining >= 24 {
            " [legacy host]"
        } else {
            ""
        }
    } else {
        ""
    };
    remaining -= legacy_badge.width();

    if let Some(workspace) = layout
        .workspaces
        .iter()
        .find(|item| item.id == location.workspace)
    {
        if remaining >= 26 {
            let name = clip(&workspace.label, (remaining / 4).min(18));
            if !name.is_empty() {
                text.push_str("  ");
                text.push_str(&name);
                remaining -= 2 + name.width();
            }
        }
        let pane = pane
            .map(|title| clip(title, remaining.saturating_sub(12) / 2))
            .filter(|title| !title.is_empty());
        let pane_width = pane.as_ref().map_or(0, |title| title.width() + 3);
        append_tabs(
            &mut text,
            workspace,
            location,
            remaining.saturating_sub(pane_width),
        );
        if let Some(title) = pane {
            text.push_str(" · ");
            text.push_str(&title);
        }
    }
    text.push_str(legacy_badge);
    text.push_str(help);
    text
}

fn append_tabs(text: &mut String, workspace: &Workspace, location: Location, mut room: usize) {
    let Some(active) = workspace.tabs.iter().position(|tab| tab.id == location.tab) else {
        return;
    };
    let tabs: Vec<_> = workspace
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| tab_label(index, &tab.label, index == active, room))
        .collect();
    let mut through_active: usize = tabs[..=active].iter().map(|tab| 1 + tab.width()).sum();
    let mut start = 0;
    while through_active > room && start < active {
        through_active -= 1 + tabs[start].width();
        start += 1;
    }
    if start > 0 && room >= through_active + 2 {
        text.push_str(" <");
        room -= 2;
    }
    for (index, tab) in tabs.iter().enumerate().skip(start) {
        let width = 1 + tab.width();
        if tab.is_empty() || width > room {
            if room >= 2 {
                text.push_str(" >");
            }
            break;
        }
        text.push(' ');
        if index == active {
            text.push_str("\x1b[1;7m");
            text.push_str(tab);
            text.push_str("\x1b[22;27m");
        } else {
            text.push_str(tab);
        }
        room -= width;
    }
}

fn tab_label(index: usize, label: &str, active: bool, room: usize) -> String {
    let number = (index + 1).to_string();
    let fixed = 1 + number.len() + if active { 2 } else { 0 };
    if fixed > room {
        return String::new();
    }
    let name = clip(label, room.saturating_sub(fixed + 1).min(22));
    let item = if name.is_empty() {
        number
    } else {
        format!("{number}:{name}")
    };
    if active { format!("[{item}]") } else { item }
}

pub(in crate::terminal) fn clip(text: &str, mut room: usize) -> String {
    let mut result = String::new();
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        let width = ch.width().unwrap_or(0);
        if width > room {
            break;
        }
        if width > 0 || !result.is_empty() {
            result.push(ch);
            room -= width;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_shows_legacy_host_badge_when_outdated() {
        let layout = Layout::empty_terminal();
        let location = layout.primary().expect("initial pane");

        let wide = line(
            &layout,
            location,
            120,
            InputMode::Passthrough,
            None,
            true,
            false,
            None,
        );
        assert!(wide.contains("[legacy host · Ctrl-] R]"), "wide: {wide:?}");

        let medium = line(
            &layout,
            location,
            60,
            InputMode::Passthrough,
            None,
            true,
            false,
            None,
        );
        assert!(medium.contains("[legacy host]"), "medium: {medium:?}");

        let current = line(
            &layout,
            location,
            120,
            InputMode::Passthrough,
            None,
            false,
            false,
            None,
        );
        assert!(!current.contains("legacy host"), "current: {current:?}");

        let exited = line(
            &layout,
            location,
            120,
            InputMode::Passthrough,
            Some("Exited (7)"),
            false,
            true,
            Some("Ctrl+Shift+P"),
        );
        assert!(exited.contains("Exited (7)"), "exited: {exited:?}");
        assert!(exited.contains("Ctrl-] p x close"), "exited: {exited:?}");

        let custom_wide = line(
            &layout,
            location,
            120,
            InputMode::Passthrough,
            None,
            false,
            false,
            Some("Ctrl+Shift+P"),
        );
        assert!(custom_wide.contains("Ctrl+Shift+P commands"));

        let custom_narrow = line(
            &layout,
            location,
            40,
            InputMode::Passthrough,
            None,
            false,
            false,
            Some("Alt+P"),
        );
        assert!(custom_narrow.contains(" | Alt+P"));
    }
}
