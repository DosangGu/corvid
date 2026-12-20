use std::borrow::Cow;
use std::fmt::Write;
use std::ops::Range;
use std::sync::Arc;

use corvid_core::Viewport;
use corvid_core::layout::{Axis, CloseTarget, Layout, Location, Node, TabPlacement};
use corvid_core::navigation::{
    Direction, RankedCommand, Rect, WorkspaceCommand, pane_mode_hint, rank_commands, tab_mode_hint,
};
use corvid_protocol::wire::WheelEncoding;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use super::keys::{KeyCommand, Keymap, TabCommand, normalize_overlay_key, shortcut_keys};
use super::title_motion::{TitleMotion, TitleTarget, window};
use crate::plugins::PluginCommand;

#[derive(Clone, Copy)]
pub(in crate::terminal) enum Kind {
    Workspaces,
    Tabs,
    Panes,
    Commands,
}

pub(in crate::terminal) enum Overlay {
    List {
        kind: ListKind,
        index: usize,
        query: String,
        selected: Option<Uuid>,
    },
    Tabs(Uuid),
    Panes(Uuid),
    ConfirmWorkspace(Uuid),
}

#[derive(Clone, Copy)]
pub(in crate::terminal) enum ListKind {
    Workspaces,
    Commands,
}

#[derive(Clone, Copy)]
enum Choice {
    Command(u8),
    NewTab,
    PreviousTab,
    NextTab,
    RenameTab,
    Plugin(usize),
    PreviousCommand,
    CopyLastOutput,
    EndWorkspace,
}

impl Overlay {
    pub(in crate::terminal) fn open(kind: Kind, layout: &Layout, location: Location) -> Self {
        let (kind, index, selected) = match kind {
            Kind::Tabs => return Self::Tabs(location.tab),
            Kind::Panes => return Self::Panes(location.pane),
            Kind::Commands => (ListKind::Commands, 0, None),
            Kind::Workspaces => (
                ListKind::Workspaces,
                layout
                    .workspaces
                    .iter()
                    .position(|ws| ws.id == location.workspace)
                    .unwrap_or(0),
                Some(location.workspace),
            ),
        };
        Self::List {
            kind,
            index,
            query: String::new(),
            selected,
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(in crate::terminal) fn key(
        self,
        bytes: &[u8],
        layout: &Layout,
        location: Location,
        keymap: Keymap,
        plugin_commands: &[PluginCommand],
        recent_commands: &[String],
        mut record_recent: impl FnMut(&str),
        reorder: impl FnMut(Uuid, TabPlacement) -> Option<Arc<Layout>>,
    ) -> (Option<Self>, Option<KeyCommand>) {
        let normalized = normalize_overlay_key(bytes);
        if normalized.is_empty() {
            return (Some(self), None);
        }
        let bytes = normalized.as_ref();
        if matches!(bytes, b"\x1b" | b"\x03") {
            return (None, None);
        }
        let unfocused = |command| (None, Some(command));
        match self {
            Self::Tabs(tab) => {
                tab_keys(shortcut_keys(bytes), layout, location, keymap, tab, reorder)
            }
            Self::Panes(pane) => pane_keys(shortcut_keys(bytes), layout, location, keymap, pane),
            Self::ConfirmWorkspace(workspace) if matches!(bytes, b"\r" | b"\n") => {
                record_recent("core:end-workspace");
                unfocused(KeyCommand::End(CloseTarget::Workspace(workspace)))
            }
            Self::ConfirmWorkspace(_) => (Some(self), None),
            Self::List {
                kind,
                mut index,
                mut query,
                mut selected,
            } => {
                let items = list_choices(
                    kind,
                    &query,
                    layout,
                    keymap,
                    plugin_commands,
                    recent_commands,
                );
                index = selected
                    .and_then(|id| items.iter().position(|item| item.id() == Some(id)))
                    .unwrap_or_else(|| index.min(items.len().saturating_sub(1)));
                let original_query = query.clone();
                let mut moved = false;
                match bytes {
                    b"\r" | b"\n" => {
                        if let Some(item) = items.get(index)
                            && (item.id().is_none() || item.id() == selected)
                        {
                            match item {
                                ListChoice::Workspace(id) => {
                                    return unfocused(KeyCommand::Tab(TabCommand::Workspace(*id)));
                                }
                                ListChoice::Command(ranked) => {
                                    return execute_palette_choice(
                                        &ranked.item,
                                        location,
                                        keymap,
                                        plugin_commands,
                                        &mut record_recent,
                                    );
                                }
                            }
                        }
                    }
                    b"\x1b[A" | b"\x1bOA" | b"\x10" => {
                        if !items.is_empty() {
                            index = if index == 0 {
                                items.len() - 1
                            } else {
                                index - 1
                            };
                        }
                        moved = true;
                    }
                    b"\x1b[B" | b"\x1bOB" | b"\x0e" => {
                        if !items.is_empty() {
                            index = if index + 1 >= items.len() {
                                0
                            } else {
                                index + 1
                            };
                        }
                        moved = true;
                    }
                    b"\x1b[5~" => {
                        index = index.saturating_sub(6);
                        moved = true;
                    }
                    b"\x1b[6~" => {
                        index = (index + 6).min(items.len().saturating_sub(1));
                        moved = true;
                    }
                    b"\x1b[H" | b"\x1b[1~" | b"\x1bOH" => {
                        index = 0;
                        moved = true;
                    }
                    b"\x1b[F" | b"\x1b[4~" | b"\x1bOF" => {
                        index = items.len().saturating_sub(1);
                        moved = true;
                    }
                    b"\x15" => {
                        query.clear();
                        index = 0;
                    }
                    b"\x17" | b"\x1b\x7f" => {
                        pop_word(&mut query);
                        index = 0;
                    }
                    b"\x7f" | b"\x08" => {
                        query.pop();
                        index = 0;
                    }
                    _ => {
                        if let Ok(text) = std::str::from_utf8(bytes)
                            && !text.is_empty()
                            && text.chars().all(|ch| !ch.is_control())
                            && query.len() + text.len() <= 256
                        {
                            query.push_str(text);
                            index = 0;
                        }
                    }
                }
                if original_query != query {
                    selected = list_choices(
                        kind,
                        &query,
                        layout,
                        keymap,
                        plugin_commands,
                        recent_commands,
                    )
                    .first()
                    .and_then(ListChoice::id);
                } else if moved {
                    selected = items.get(index).and_then(ListChoice::id);
                }
                (
                    Some(Self::List {
                        kind,
                        index,
                        query,
                        selected,
                    }),
                    None,
                )
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(in crate::terminal) fn mouse(
        self,
        mouse: Mouse,
        outer: Viewport,
        location: Location,
        keymap: Keymap,
        plugin_commands: &[PluginCommand],
        recent_commands: &[String],
        mut record_recent: impl FnMut(&str),
    ) -> (Option<Self>, Option<KeyCommand>) {
        if !mouse.press {
            return (Some(self), None);
        }
        let Self::List {
            kind: ListKind::Commands,
            mut index,
            query,
            selected,
        } = self
        else {
            return (Some(self), None);
        };
        let items = ranked_palette_commands(&query, keymap, plugin_commands, recent_commands);
        let geom = palette_geometry(outer);
        if mouse.is_wheel_up() && geom.box_rect.contains(mouse.x, mouse.y) {
            index = index.saturating_sub(1);
            return (
                Some(Self::List {
                    kind: ListKind::Commands,
                    index,
                    query,
                    selected,
                }),
                None,
            );
        }
        if mouse.is_wheel_down() && geom.box_rect.contains(mouse.x, mouse.y) {
            index = (index + 1).min(items.len().saturating_sub(1));
            return (
                Some(Self::List {
                    kind: ListKind::Commands,
                    index,
                    query,
                    selected,
                }),
                None,
            );
        }
        if mouse.is_primary() {
            if !geom.compact && !geom.box_rect.contains(mouse.x, mouse.y) {
                return (None, None);
            }
            if mouse.y >= geom.list_start_row
                && mouse.y < geom.list_start_row.saturating_add(geom.list_rows as u16)
            {
                let rows = build_palette_rows(&items, &query);
                let clamped = index.min(items.len().saturating_sub(1));
                let (scroll_start, _) = palette_visible_window(&rows, clamped, geom.list_rows);
                let row_idx = scroll_start + usize::from(mouse.y - geom.list_start_row);
                if let Some(PaletteRow::CommandItem { item_index, .. }) = rows.get(row_idx)
                    && let Some(entry) = items.get(*item_index)
                {
                    return execute_palette_choice(
                        &entry.item,
                        location,
                        keymap,
                        plugin_commands,
                        &mut record_recent,
                    );
                }
            }
        }
        (
            Some(Self::List {
                kind: ListKind::Commands,
                index,
                query,
                selected,
            }),
            None,
        )
    }

    pub(in crate::terminal) fn title_target<'a>(
        &self,
        layout: &'a Layout,
        outer: Viewport,
    ) -> Option<TitleTarget<'a>> {
        let Self::List {
            kind: ListKind::Workspaces,
            selected: Some(id),
            query,
            ..
        } = self
        else {
            return None;
        };
        // Keep a terminal row above the workspace picker and its controls.
        if outer.rows.get() <= 3 {
            return None;
        }
        let title = &layout
            .workspaces
            .iter()
            .find(|workspace| workspace.id == *id)?
            .label;
        title
            .to_lowercase()
            .contains(&query.to_lowercase())
            .then_some((
                *id,
                title.as_str(),
                usize::from(outer.cols.get().saturating_sub(2)),
            ))
    }

    #[expect(clippy::too_many_arguments)]
    pub(in crate::terminal) fn paint(
        &self,
        layout: &Layout,
        location: Location,
        keymap: Keymap,
        palette_shortcut: Option<&str>,
        plugin_commands: &[PluginCommand],
        recent_commands: &[String],
        outer: Viewport,
        motion: &TitleMotion,
    ) -> String {
        let mut lines = Vec::new();
        match self {
            Self::List {
                kind: ListKind::Commands,
                index,
                query,
                ..
            } => {
                let items =
                    ranked_palette_commands(query, keymap, plugin_commands, recent_commands);
                let total = palette_commands(keymap, plugin_commands).len();
                return paint_command_palette(
                    outer,
                    query,
                    *index,
                    &items,
                    total,
                    palette_shortcut,
                );
            }
            Self::List {
                kind: ListKind::Workspaces,
                index,
                query,
                selected,
            } => {
                lines.push("Workspaces · ↑/↓ Choose · Enter Open · Esc Cancel".into());
                lines.push(format!("Search: {query}"));
                let items = workspace_choices(query, layout);
                let index = selected
                    .and_then(|id| items.iter().position(|(_, ws_id)| *ws_id == id))
                    .unwrap_or(*index);
                let visible = usize::from(outer.rows.get()).saturating_sub(lines.len() + 1);
                let start = index
                    .saturating_sub(visible / 2)
                    .min(items.len().saturating_sub(visible));
                lines.extend(items.into_iter().enumerate().skip(start).take(visible).map(
                    |(row, (label, ws_id))| {
                        if row == index && Some(ws_id) == *selected {
                            format!("> {}", motion.visible())
                        } else {
                            format!("{} {label}", if row == index { '>' } else { ' ' })
                        }
                    },
                ));
            }
            Self::Tabs(_) => lines.push(tab_mode_hint(keymap.close, true, keymap.naming).into()),
            Self::Panes(pane) => {
                let label = layout
                    .panes(location.workspace, location.tab)
                    .iter()
                    .position(|item| item.pane == *pane)
                    .map_or_else(|| "Panes".into(), |index| format!("Pane {}", index + 1));
                lines.push(format!("{label} · {}", pane_mode_hint(keymap.close)));
            }
            Self::ConfirmWorkspace(_) => {
                lines.push("End the current workspace and its terminals?".into());
                lines.push("Enter End terminals · Esc Cancel".into());
            }
        }
        paint_lines(outer, &lines)
    }
}

fn pane_keys(
    bytes: &[u8],
    layout: &Layout,
    location: Location,
    keymap: Keymap,
    mut pane: Uuid,
) -> (Option<Overlay>, Option<KeyCommand>) {
    if matches!(bytes, b"\r" | b"\n") {
        return (None, Some(KeyCommand::Tab(TabCommand::Pane(pane))));
    }
    let step = |pane, dir| neighbor(layout, location, pane, dir).unwrap_or(pane);
    if let Some(dir) = direction(bytes) {
        return (Some(Overlay::Panes(step(pane, dir))), None);
    }
    if bytes.iter().all(u8::is_ascii_graphic) {
        // Several printable keys can arrive in the same input chunk.
        for key in bytes {
            match key {
                b'h' => pane = step(pane, Direction::Left),
                b'j' => pane = step(pane, Direction::Down),
                b'k' => pane = step(pane, Direction::Up),
                b'l' => pane = step(pane, Direction::Right),
                b'r' | b'd' => {
                    let axis = if *key == b'r' {
                        Axis::Horizontal
                    } else {
                        Axis::Vertical
                    };
                    return (None, Some(KeyCommand::Tab(TabCommand::SplitAt(pane, axis))));
                }
                b'x' if keymap.close => {
                    return (
                        None,
                        Some(KeyCommand::End(CloseTarget::Pane(Location {
                            pane,
                            ..location
                        }))),
                    );
                }
                _ => {}
            }
        }
    }
    (Some(Overlay::Panes(pane)), None)
}

fn tab_keys(
    bytes: &[u8],
    layout: &Layout,
    location: Location,
    keymap: Keymap,
    mut tab: Uuid,
    mut reorder: impl FnMut(Uuid, TabPlacement) -> Option<Arc<Layout>>,
) -> (Option<Overlay>, Option<KeyCommand>) {
    if matches!(bytes, b"\r" | b"\n") {
        return (None, Some(KeyCommand::Tab(TabCommand::Select(tab))));
    }
    let keys = match direction(bytes) {
        Some(Direction::Left | Direction::Up) => b"h",
        Some(Direction::Right | Direction::Down) => b"l",
        None if bytes.iter().all(u8::is_ascii_graphic) => bytes,
        None => return (Some(Overlay::Tabs(tab)), None),
    };
    // The client may send consecutive printable keys in one input chunk.
    let mut updated = None;
    for key in keys {
        match key {
            b'h' | b'l' => {
                tab = step_tab(
                    updated.as_deref().unwrap_or(layout),
                    location,
                    tab,
                    *key == b'h',
                );
            }
            b'[' | b']' => {
                let step = if *key == b'[' {
                    TabPlacement::Left
                } else {
                    TabPlacement::Right
                };
                let Some(layout) = reorder(tab, step) else {
                    break;
                };
                updated = Some(layout);
            }
            b'n' => return (None, Some(KeyCommand::Tab(TabCommand::Create))),
            b'r' if keymap.naming => return (None, Some(KeyCommand::BeginRename(Some(tab)))),
            b'x' if keymap.close => {
                return (
                    None,
                    Some(KeyCommand::End(CloseTarget::Tab {
                        workspace: location.workspace,
                        tab,
                    })),
                );
            }
            _ => {}
        }
    }
    (Some(Overlay::Tabs(tab)), None)
}

fn step_tab(layout: &Layout, location: Location, selected: Uuid, previous: bool) -> Uuid {
    let Some(workspace) = layout
        .workspaces
        .iter()
        .find(|ws| ws.id == location.workspace)
    else {
        return selected;
    };
    let Some(index) = workspace
        .tabs
        .iter()
        .position(|tab| tab.id == selected)
        .or_else(|| workspace.tabs.iter().position(|tab| tab.id == location.tab))
    else {
        return selected;
    };
    let next = if previous {
        index.saturating_sub(1)
    } else {
        (index + 1).min(workspace.tabs.len() - 1)
    };
    workspace.tabs[next].id
}

struct PaletteCommand {
    id: String,
    category: String,
    label: String,
    shortcut: Option<char>,
    choice: Choice,
}

enum ListChoice {
    Workspace(Uuid),
    Command(RankedCommand<PaletteCommand>),
}

impl ListChoice {
    fn id(&self) -> Option<Uuid> {
        match self {
            Self::Workspace(id) => Some(*id),
            Self::Command(_) => None,
        }
    }
}

fn list_choices(
    kind: ListKind,
    query: &str,
    layout: &Layout,
    keymap: Keymap,
    plugin_commands: &[PluginCommand],
    recent_commands: &[String],
) -> Vec<ListChoice> {
    match kind {
        ListKind::Workspaces => workspace_choices(query, layout)
            .into_iter()
            .map(|(_, id)| ListChoice::Workspace(id))
            .collect(),
        ListKind::Commands => {
            ranked_palette_commands(query, keymap, plugin_commands, recent_commands)
                .into_iter()
                .map(ListChoice::Command)
                .collect()
        }
    }
}

fn workspace_choices(query: &str, layout: &Layout) -> Vec<(String, Uuid)> {
    let query = query.to_lowercase();
    layout
        .workspaces
        .iter()
        .filter(|workspace| workspace.label.to_lowercase().contains(&query))
        .map(|workspace| (workspace.label.clone(), workspace.id))
        .collect()
}

fn palette_commands(keymap: Keymap, plugin_commands: &[PluginCommand]) -> Vec<PaletteCommand> {
    let mut commands: Vec<_> = WorkspaceCommand::ALL
        .into_iter()
        .filter_map(|action| {
            let key = action.key() as u8;
            keymap.command(&[key]).map(|_| PaletteCommand {
                id: format!("core:{}", action.key()),
                category: match action {
                    WorkspaceCommand::Workspaces | WorkspaceCommand::Detach => "Workspace",
                    WorkspaceCommand::Tabs => "Tab",
                    WorkspaceCommand::Panes => "Pane",
                    WorkspaceCommand::Commands => "App",
                }
                .into(),
                label: action.label().into(),
                shortcut: Some(action.key()),
                choice: Choice::Command(key),
            })
        })
        .collect();
    if keymap.tabs {
        commands.extend([
            PaletteCommand {
                id: "core:new-tab".into(),
                category: "Tab".into(),
                label: "New tab".into(),
                shortcut: (!keymap.workspace_ui).then_some('t'),
                choice: Choice::NewTab,
            },
            PaletteCommand {
                id: "core:previous-tab".into(),
                category: "Tab".into(),
                label: "Previous tab".into(),
                shortcut: None,
                choice: Choice::PreviousTab,
            },
            PaletteCommand {
                id: "core:next-tab".into(),
                category: "Tab".into(),
                label: "Next tab".into(),
                shortcut: None,
                choice: Choice::NextTab,
            },
        ]);
    }
    if keymap.naming {
        commands.push(PaletteCommand {
            id: "core:rename-tab".into(),
            category: "Tab".into(),
            label: "Rename tab".into(),
            shortcut: None,
            choice: Choice::RenameTab,
        });
    }
    if keymap.workspace_ui {
        for (index, cmd) in plugin_commands.iter().enumerate() {
            if cmd.can_launch && !keymap.tabs {
                continue;
            }
            commands.push(PaletteCommand {
                id: format!("plugin:{}:{}", cmd.plugin_id, cmd.action_id),
                category: cmd.plugin_name.clone(),
                label: cmd.title.clone(),
                shortcut: None,
                choice: Choice::Plugin(index),
            });
        }
    }
    if keymap.panes {
        commands.extend([
            PaletteCommand {
                id: "core:o".into(),
                category: "Pane".into(),
                label: "Next pane".into(),
                shortcut: Some('o'),
                choice: Choice::Command(b'o'),
            },
            PaletteCommand {
                id: "core:split-right".into(),
                category: "Pane".into(),
                label: "Split right".into(),
                shortcut: Some('%'),
                choice: Choice::Command(b'%'),
            },
            PaletteCommand {
                id: "core:split-down".into(),
                category: "Pane".into(),
                label: "Split down".into(),
                shortcut: Some('"'),
                choice: Choice::Command(b'"'),
            },
        ]);
    }
    if keymap.command_history {
        commands.extend([
            PaletteCommand {
                id: "core:previous-prompt".into(),
                category: "Terminal".into(),
                label: "Previous command".into(),
                shortcut: None,
                choice: Choice::PreviousCommand,
            },
            PaletteCommand {
                id: "core:copy-last-output".into(),
                category: "Terminal".into(),
                label: "Copy last command output".into(),
                shortcut: None,
                choice: Choice::CopyLastOutput,
            },
        ]);
    }
    if keymap.close {
        commands.extend([
            PaletteCommand {
                id: "core:R".into(),
                category: "Pane".into(),
                label: "Restart pane".into(),
                shortcut: Some('R'),
                choice: Choice::Command(b'R'),
            },
            PaletteCommand {
                id: "core:end-workspace".into(),
                category: "Workspace".into(),
                label: "End workspace…".into(),
                shortcut: None,
                choice: Choice::EndWorkspace,
            },
        ]);
    }
    if keymap.disconnect {
        commands.push(PaletteCommand {
            id: "core:disconnect-other-clients".into(),
            category: "Session".into(),
            label: "Disconnect other clients".into(),
            shortcut: Some('D'),
            choice: Choice::Command(b'D'),
        });
    }
    commands
}

fn ranked_palette_commands(
    query: &str,
    keymap: Keymap,
    plugin_commands: &[PluginCommand],
    recent_commands: &[String],
) -> Vec<RankedCommand<PaletteCommand>> {
    rank_commands(
        palette_commands(keymap, plugin_commands),
        query,
        recent_commands,
        |cmd| Cow::Borrowed(cmd.id.as_str()),
        |cmd| cmd.category.as_str(),
        |cmd| cmd.label.as_str(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanStyle {
    Normal,
    Dim,
    Highlight,
}

impl SpanStyle {
    fn sgr(self, invert_line: bool) -> &'static str {
        match (invert_line, self) {
            (false, Self::Normal) => "\x1b[0m",
            (false, Self::Dim) => "\x1b[0;2m",
            (false, Self::Highlight) => "\x1b[0;1;4m",
            (true, Self::Normal) => "\x1b[0;7m",
            (true, Self::Dim) => "\x1b[0;7;2m",
            (true, Self::Highlight) => "\x1b[0;7;1;4m",
        }
    }
}

struct StyledSpan {
    text: String,
    style: SpanStyle,
}

struct StyledLine {
    invert_line: bool,
    spans: Vec<StyledSpan>,
}

impl StyledLine {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            invert_line: false,
            spans: vec![StyledSpan {
                text: text.into(),
                style: SpanStyle::Normal,
            }],
        }
    }

    fn dim(text: impl Into<String>) -> Self {
        Self {
            invert_line: false,
            spans: vec![StyledSpan {
                text: text.into(),
                style: SpanStyle::Dim,
            }],
        }
    }

    fn inverted(text: impl Into<String>) -> Self {
        Self {
            invert_line: true,
            spans: vec![StyledSpan {
                text: text.into(),
                style: SpanStyle::Normal,
            }],
        }
    }
}

fn push_highlighted_spans(
    spans: &mut Vec<StyledSpan>,
    text: &str,
    ranges: &[Range<usize>],
    base: SpanStyle,
) {
    let mut cursor = 0;
    for range in ranges {
        if range.start > cursor {
            spans.push(StyledSpan {
                text: text[cursor..range.start].to_owned(),
                style: base,
            });
        }
        spans.push(StyledSpan {
            text: text[range.start..range.end].to_owned(),
            style: SpanStyle::Highlight,
        });
        cursor = range.end;
    }
    if cursor < text.len() {
        spans.push(StyledSpan {
            text: text[cursor..].to_owned(),
            style: base,
        });
    }
}

fn execute_palette_choice(
    cmd: &PaletteCommand,
    location: Location,
    keymap: Keymap,
    plugin_commands: &[PluginCommand],
    record_recent: &mut impl FnMut(&str),
) -> (Option<Overlay>, Option<KeyCommand>) {
    match cmd.choice {
        Choice::Command(key) => {
            if let Some(command) = keymap.command(&[key]) {
                record_recent(&cmd.id);
                (None, Some(command))
            } else {
                (None, None)
            }
        }
        Choice::NewTab => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::Tab(TabCommand::Create)))
        }
        Choice::PreviousTab => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::Tab(TabCommand::Previous)))
        }
        Choice::NextTab => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::Tab(TabCommand::Next)))
        }
        Choice::RenameTab => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::BeginRename(Some(location.tab))))
        }
        Choice::Plugin(idx) => {
            if let Some(plugin) = plugin_commands.get(idx) {
                record_recent(&cmd.id);
                (
                    None,
                    Some(KeyCommand::InvokePlugin {
                        plugin_id: plugin.plugin_id.clone(),
                        action_id: plugin.action_id.clone(),
                        title: plugin.title.clone(),
                    }),
                )
            } else {
                (None, None)
            }
        }
        Choice::PreviousCommand => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::PreviousCommand))
        }
        Choice::CopyLastOutput => {
            record_recent(&cmd.id);
            (None, Some(KeyCommand::CopyLastOutput))
        }
        Choice::EndWorkspace => (Some(Overlay::ConfirmWorkspace(location.workspace)), None),
    }
}

fn pop_word(query: &mut String) {
    while query.ends_with(char::is_whitespace) {
        query.pop();
    }
    while query
        .chars()
        .next_back()
        .is_some_and(|ch| !ch.is_whitespace())
    {
        query.pop();
    }
}

struct PaletteLayout {
    box_rect: Rect,
    list_start_row: u16,
    list_rows: usize,
    inner_width: usize,
    compact: bool,
}

fn palette_geometry(outer: Viewport) -> PaletteLayout {
    let cols = outer.cols.get();
    let rows = outer.rows.get();
    if cols < 36 || rows < 8 {
        let list_rows = usize::from(rows).saturating_sub(3);
        let list_start_row = rows.saturating_sub(list_rows as u16 + 1);
        return PaletteLayout {
            box_rect: Rect {
                x: 0,
                y: 0,
                width: cols,
                height: rows,
            },
            list_start_row,
            list_rows,
            inner_width: usize::from(cols),
            compact: true,
        };
    }
    let width = cols.saturating_sub(4).clamp(34, 74);
    let height = rows.saturating_sub(4).clamp(7, 18);
    let x = (cols - width) / 2;
    let mut y = (rows - height) / 3;
    if rows > height + 1 && y == 0 {
        y = 1;
    }
    PaletteLayout {
        box_rect: Rect {
            x,
            y,
            width,
            height,
        },
        list_start_row: y + 3,
        list_rows: usize::from(height - 4),
        inner_width: usize::from(width - 2),
        compact: false,
    }
}

enum PaletteRow {
    SectionHeader(String),
    CommandItem {
        item_index: usize,
        show_category_prefix: bool,
    },
}

fn build_palette_rows(items: &[RankedCommand<PaletteCommand>], query: &str) -> Vec<PaletteRow> {
    if items.is_empty() {
        return Vec::new();
    }
    if !query.trim().is_empty() {
        return (0..items.len())
            .map(|item_index| PaletteRow::CommandItem {
                item_index,
                show_category_prefix: true,
            })
            .collect();
    }

    let mut rows = Vec::new();
    let recent_count = items
        .iter()
        .take_while(|entry| entry.matched.recent)
        .count();
    if recent_count > 0 {
        rows.push(PaletteRow::SectionHeader("Recently used".to_owned()));
        for item_index in 0..recent_count {
            rows.push(PaletteRow::CommandItem {
                item_index,
                show_category_prefix: true,
            });
        }
    }

    let mut current_header: Option<String> = None;
    for (item_index, entry) in items.iter().enumerate().skip(recent_count) {
        let header = if matches!(entry.item.choice, Choice::Plugin(_)) {
            format!("Plugin · {}", entry.item.category)
        } else {
            entry.item.category.clone()
        };
        if current_header.as_deref() != Some(header.as_str()) {
            rows.push(PaletteRow::SectionHeader(header.clone()));
            current_header = Some(header);
        }
        rows.push(PaletteRow::CommandItem {
            item_index,
            show_category_prefix: false,
        });
    }
    rows
}

fn palette_visible_window(
    rows: &[PaletteRow],
    selected_item_index: usize,
    visible_rows: usize,
) -> (usize, usize) {
    if visible_rows == 0 || rows.is_empty() {
        return (0, 0);
    }
    let selected_visual = rows
        .iter()
        .position(|row| {
            matches!(
                row,
                PaletteRow::CommandItem { item_index, .. } if *item_index == selected_item_index
            )
        })
        .unwrap_or(0);
    let max_start = rows.len().saturating_sub(visible_rows);
    let start = if selected_item_index == 0 && selected_visual < visible_rows {
        0
    } else {
        selected_visual
            .saturating_sub(visible_rows / 2)
            .min(max_start)
    };
    (start, (start + visible_rows).min(rows.len()))
}

fn command_styled_line(
    entry: &RankedCommand<PaletteCommand>,
    selected: bool,
    show_category_prefix: bool,
    max_width: usize,
) -> StyledLine {
    let cmd = &entry.item;
    let badge = cmd.shortcut.map(|key| {
        if max_width >= 48 {
            format!("[Ctrl+] {key}]")
        } else {
            format!("[{key}]")
        }
    });
    let badge_width = badge.as_deref().map_or(0, |text| text.width() + 2);
    let content_budget = max_width.saturating_sub(badge_width);

    let mut spans = vec![StyledSpan {
        text: if selected { "▸ " } else { "  " }.to_owned(),
        style: SpanStyle::Normal,
    }];
    let mut used = 2usize;

    if show_category_prefix && !cmd.category.is_empty() {
        let cat_width = cmd.category.width() + 2;
        if used + cat_width < content_budget {
            push_highlighted_spans(
                &mut spans,
                &cmd.category,
                &entry.matched.category_matches,
                SpanStyle::Dim,
            );
            spans.push(StyledSpan {
                text: ": ".to_owned(),
                style: SpanStyle::Dim,
            });
            used += cat_width;
        }
    }
    push_highlighted_spans(
        &mut spans,
        &cmd.label,
        &entry.matched.label_matches,
        SpanStyle::Normal,
    );
    used += cmd.label.width();

    if let Some(badge) = badge {
        if used < content_budget {
            let pad = content_budget - used;
            spans.push(StyledSpan {
                text: " ".repeat(pad),
                style: SpanStyle::Normal,
            });
        } else {
            spans.push(StyledSpan {
                text: "  ".to_owned(),
                style: SpanStyle::Normal,
            });
        }
        spans.push(StyledSpan {
            text: badge,
            style: SpanStyle::Dim,
        });
    }
    StyledLine {
        invert_line: selected,
        spans,
    }
}

fn paint_command_palette(
    outer: Viewport,
    query: &str,
    index: usize,
    items: &[RankedCommand<PaletteCommand>],
    total: usize,
    palette_shortcut: Option<&str>,
) -> String {
    let geom = palette_geometry(outer);
    let rows = build_palette_rows(items, query);
    let clamped_index = index.min(items.len().saturating_sub(1));
    let (scroll_start, scroll_end) = palette_visible_window(&rows, clamped_index, geom.list_rows);

    if geom.compact {
        let mut all_lines = vec![
            StyledLine::inverted("CORVID COMMANDS"),
            StyledLine::plain(format!("/ {query}▌")),
        ];
        if items.is_empty() {
            all_lines.push(StyledLine::dim("  No matching commands"));
        } else {
            for row in &rows[scroll_start..scroll_end] {
                match row {
                    PaletteRow::SectionHeader(header) => {
                        all_lines.push(StyledLine::dim(format!("  {header}")));
                    }
                    PaletteRow::CommandItem {
                        item_index,
                        show_category_prefix,
                    } => {
                        all_lines.push(command_styled_line(
                            &items[*item_index],
                            *item_index == clamped_index,
                            *show_category_prefix,
                            geom.inner_width,
                        ));
                    }
                }
            }
        }
        return paint_styled_lines(outer, &all_lines);
    }

    let inner_w = geom.inner_width;
    let x = geom.box_rect.x + 1;
    let y = geom.box_rect.y + 1;
    let mut frame = String::from("\x1b[?25l\x1b[?7l\x1b[0m");

    // Top border with title and active shortcut badge.
    let title = " Command Palette ";
    let badge = format!(" [{}] ", palette_shortcut.unwrap_or("Ctrl+] ?"));
    let dash_total = inner_w.saturating_sub(title.width() + badge.width() + 1);
    let top_border = format!(
        "╭─{title}{}{}╮",
        "─".repeat(dash_total),
        if title.width() + badge.width() < inner_w {
            badge.as_str()
        } else {
            ""
        }
    );
    let _ = write!(
        frame,
        "\x1b[{y};{x}H\x1b[0;2m{}\x1b[0m",
        window(&top_border, usize::from(geom.box_rect.width), 0)
    );

    // Search row with cursor and right-aligned match count.
    let count_text = format!("{} / {total} ", items.len());
    let search_budget = inner_w.saturating_sub(count_text.width() + 2);
    let mut search_spans = vec![StyledSpan {
        text: " / ".to_owned(),
        style: SpanStyle::Dim,
    }];
    if query.is_empty() {
        search_spans.push(StyledSpan {
            text: "Type to filter commands…".to_owned(),
            style: SpanStyle::Dim,
        });
    } else {
        search_spans.push(StyledSpan {
            text: format!("{query}▌"),
            style: SpanStyle::Normal,
        });
    }
    let search_used: usize = search_spans.iter().map(|s| s.text.width()).sum();
    let pad = (search_budget + 2).saturating_sub(search_used);
    search_spans.push(StyledSpan {
        text: " ".repeat(pad),
        style: SpanStyle::Normal,
    });
    search_spans.push(StyledSpan {
        text: count_text,
        style: SpanStyle::Dim,
    });
    write_boxed_line(
        &mut frame,
        y + 1,
        x,
        inner_w,
        &StyledLine {
            invert_line: false,
            spans: search_spans,
        },
        '│',
    );

    // Divider row.
    let _ = write!(
        frame,
        "\x1b[{};{x}H\x1b[0;2m├{}┤\x1b[0m",
        y + 2,
        "─".repeat(inner_w)
    );

    // Scrollbar math.
    let needs_scrollbar = rows.len() > geom.list_rows && geom.list_rows > 0;
    let thumb_len = if needs_scrollbar {
        ((geom.list_rows * geom.list_rows) / rows.len()).max(1)
    } else {
        0
    };
    let thumb_start = if needs_scrollbar && rows.len() > geom.list_rows {
        let track = geom.list_rows.saturating_sub(thumb_len);
        (scroll_start * track) / (rows.len() - geom.list_rows)
    } else {
        0
    };

    // Body rows.
    for offset in 0..geom.list_rows {
        let row_y = y + 3 + offset as u16;
        let right_border =
            if needs_scrollbar && offset >= thumb_start && offset < thumb_start + thumb_len {
                '┃'
            } else {
                '│'
            };
        let styled = if items.is_empty() && offset == 0 {
            StyledLine::dim("  No matching commands")
        } else if let Some(row) = rows.get(scroll_start + offset) {
            match row {
                PaletteRow::SectionHeader(header) => StyledLine::dim(format!("  {header}")),
                PaletteRow::CommandItem {
                    item_index,
                    show_category_prefix,
                } => command_styled_line(
                    &items[*item_index],
                    *item_index == clamped_index,
                    *show_category_prefix,
                    inner_w,
                ),
            }
        } else {
            StyledLine::plain("")
        };
        write_boxed_line(&mut frame, row_y, x, inner_w, &styled, right_border);
    }

    // Footer border.
    let footer_hint = if inner_w >= 44 {
        " ↑/↓ · Ctrl+P/N · Enter Run · Esc Cancel "
    } else {
        " ↑/↓ · Enter · Esc "
    };
    let footer_dashes = inner_w.saturating_sub(footer_hint.width() + 1);
    let bottom = format!("╰─{footer_hint}{}╯", "─".repeat(footer_dashes));
    let bottom_y = y + geom.box_rect.height - 1;
    let _ = write!(
        frame,
        "\x1b[{bottom_y};{x}H\x1b[0;2m{}\x1b[0m\x1b[?7h",
        window(&bottom, usize::from(geom.box_rect.width), 0)
    );
    frame
}

fn write_boxed_line(
    frame: &mut String,
    row: u16,
    x: u16,
    inner_width: usize,
    line: &StyledLine,
    right_border: char,
) {
    let base_sgr = SpanStyle::Normal.sgr(line.invert_line);
    let _ = write!(frame, "\x1b[{row};{x}H\x1b[0;2m│{base_sgr}");
    let mut remaining = inner_width;
    let mut current_style = SpanStyle::Normal;
    for span in &line.spans {
        if remaining == 0 {
            break;
        }
        let mut clipped = String::new();
        for grapheme in span.text.graphemes(true) {
            if grapheme
                .chars()
                .any(|ch| ch.is_control() || super::super::screen::is_bidi_control(ch))
            {
                continue;
            }
            let cells = grapheme.width();
            if cells > remaining {
                remaining = 0;
                break;
            }
            clipped.push_str(grapheme);
            remaining -= cells;
        }
        if !clipped.is_empty() {
            if span.style != current_style {
                frame.push_str(span.style.sgr(line.invert_line));
                current_style = span.style;
            }
            frame.push_str(&clipped);
        }
    }
    if remaining > 0 {
        if current_style != SpanStyle::Normal {
            frame.push_str(base_sgr);
        }
        for _ in 0..remaining {
            frame.push(' ');
        }
    }
    let _ = write!(frame, "\x1b[0;2m{right_border}\x1b[0m");
}

fn paint_styled_lines(outer: Viewport, lines: &[StyledLine]) -> String {
    let rows = usize::from(outer.rows.get());
    let count = lines.len().min(rows);
    let max_cols = usize::from(outer.cols.get());
    let mut frame = String::from("\x1b[?25l\x1b[?7l\x1b[0m");
    for (index, line) in lines.iter().take(count).enumerate() {
        let row = rows - count + index + 1;
        let base_sgr = SpanStyle::Normal.sgr(line.invert_line);
        let _ = write!(frame, "\x1b[{row};1H{base_sgr}\x1b[2K");
        let mut remaining = max_cols;
        let mut current_style = SpanStyle::Normal;
        for span in &line.spans {
            if remaining == 0 {
                break;
            }
            let mut clipped = String::new();
            for grapheme in span.text.graphemes(true) {
                if grapheme
                    .chars()
                    .any(|ch| ch.is_control() || super::super::screen::is_bidi_control(ch))
                {
                    continue;
                }
                let cells = grapheme.width();
                if cells > remaining {
                    remaining = 0;
                    break;
                }
                clipped.push_str(grapheme);
                remaining -= cells;
            }
            if !clipped.is_empty() {
                if span.style != current_style {
                    frame.push_str(span.style.sgr(line.invert_line));
                    current_style = span.style;
                }
                frame.push_str(&clipped);
            }
        }
    }
    frame.push_str("\x1b[0m\x1b[?7h");
    frame
}

pub(in crate::terminal) fn paint_lines(outer: Viewport, lines: &[String]) -> String {
    let rows = usize::from(outer.rows.get());
    let count = lines.len().min(rows);
    let mut frame = String::from("\x1b[?25l\x1b[?7l\x1b[0m");
    for (index, line) in lines.iter().take(count).enumerate() {
        let row = rows - count + index + 1;
        let style = if index == 0 { "\x1b[0;7m" } else { "\x1b[0m" };
        let _ = write!(
            frame,
            "\x1b[{row};1H{style}\x1b[2K{}",
            window(line, usize::from(outer.cols.get()), 0)
        );
    }
    frame.push_str("\x1b[0m\x1b[?7h");
    frame
}

pub(in crate::terminal) fn panes(
    layout: &Layout,
    location: Location,
    rect: Rect,
) -> Vec<(Uuid, Rect)> {
    let Some(tab) = layout
        .workspaces
        .iter()
        .find(|ws| ws.id == location.workspace)
        .and_then(|ws| ws.tabs.iter().find(|tab| tab.id == location.tab))
    else {
        return Vec::new();
    };
    fn visit(node: &Node, rect: Rect, panes: &mut Vec<(Uuid, Rect)>) {
        match node {
            Node::Pane { id, .. } => panes.push((*id, rect)),
            Node::Split { axis, children } => {
                for (index, child) in children.iter().enumerate() {
                    visit(child, rect.split(*axis, index, children.len()), panes);
                }
            }
        }
    }
    let mut panes = Vec::new();
    visit(&tab.root, rect, &mut panes);
    panes
}

pub(in crate::terminal) fn neighbor(
    layout: &Layout,
    location: Location,
    pane: Uuid,
    direction: Direction,
) -> Option<Uuid> {
    let panes = panes(layout, location, Rect::UNIT);
    Rect::neighbor(&panes, &pane, direction).map(|index| panes[index].0)
}

pub(in crate::terminal) fn direction(bytes: &[u8]) -> Option<Direction> {
    Some(match bytes {
        b"\x1b[D" | b"\x1bOD" => Direction::Left,
        b"\x1b[C" | b"\x1bOC" => Direction::Right,
        b"\x1b[A" | b"\x1bOA" => Direction::Up,
        b"\x1b[B" | b"\x1bOB" => Direction::Down,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Mouse {
    pub(in crate::terminal) x: u16,
    pub(in crate::terminal) y: u16,
    button: u8,
    press: bool,
}

impl Mouse {
    pub(in crate::terminal) fn parse(bytes: &[u8]) -> Option<Self> {
        let params = std::str::from_utf8(bytes.strip_prefix(b"\x1b[<")?).ok()?;
        let press = params.ends_with('M');
        let mut fields = params.strip_suffix(['M', 'm'])?.split(';');
        let button = fields.next()?.parse().ok()?;
        let x = fields.next()?.parse::<u16>().ok()?.checked_sub(1)?;
        let y = fields.next()?.parse::<u16>().ok()?.checked_sub(1)?;
        fields.next().is_none().then_some(Self {
            x,
            y,
            button,
            press,
        })
    }

    pub(in crate::terminal) fn is_primary(self) -> bool {
        self.button == 0 && self.press
    }

    pub(in crate::terminal) fn is_wheel_up(self) -> bool {
        self.press && (self.button & 64) != 0 && (self.button & 1) == 0
    }

    pub(in crate::terminal) fn is_wheel_down(self) -> bool {
        self.press && (self.button & 64) != 0 && (self.button & 1) != 0
    }

    pub(in crate::terminal) fn is_button_press(self) -> bool {
        self.press && (self.button & (32 | 64)) == 0 && (self.button & 3) != 3
    }

    pub(in crate::terminal) fn button_code(self) -> u8 {
        self.button & 3
    }

    pub(in crate::terminal) fn is_release_of(self, code: u8) -> bool {
        !self.press
            && (self.button & (32 | 64)) == 0
            && ((self.button & 3) == code || (self.button & 3) == 3)
    }

    pub(in crate::terminal) fn relative(self, rect: Rect) -> Option<Self> {
        rect.contains(self.x, self.y).then(|| Self {
            x: self.x - rect.x,
            y: self.y - rect.y,
            ..self
        })
    }

    pub(in crate::terminal) fn encode(
        self,
        encoding: WheelEncoding,
        complete_click: bool,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        let press = if complete_click {
            &[true, false][..]
        } else {
            std::slice::from_ref(&self.press)
        };
        for &press in press {
            let button = if press || encoding == WheelEncoding::Sgr {
                self.button
            } else {
                (self.button & !3) | 3
            };
            if let Some(encoded) = corvid_vt::mouse::encode_raw_mouse_event(
                encoding,
                button,
                press,
                u32::from(self.x) + 1,
                u32::from(self.y) + 1,
                false,
            ) {
                bytes.extend(encoded);
            }
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_layout() -> (Layout, Location) {
        let mut layout = Layout::empty_terminal();
        let location = layout.add_workspace("main".into(), "Shell".into()).unwrap();
        (layout, location)
    }

    fn workspace_keymap() -> Keymap {
        Keymap {
            workspace_ui: true,
            tabs: true,
            panes: true,
            ..Default::default()
        }
    }

    #[test]
    fn keymap_ignores_removed_plugin_and_tab_shortcuts_in_workspace_ui() {
        let keymap = workspace_keymap();
        assert!(matches!(keymap.command(b"d"), Some(KeyCommand::Detach)));
        assert!(keymap.command(b"a").is_none());
        assert!(keymap.command("ㅁ".as_bytes()).is_none());
        // Removed tab-level leader shortcuts no longer dispatch directly in workspace_ui mode.
        assert!(keymap.command(b".").is_none());
        assert!(keymap.command(b"[").is_none());
        assert!(keymap.command(b"]").is_none());
    }

    #[test]
    fn tab_mode_and_command_palette_support_rename_and_general_plugin_commands() {
        let (layout, location) = test_layout();
        let keymap = Keymap {
            naming: true,
            ..workspace_keymap()
        };
        let reorder = |_, _| None;

        let (next, cmd) = Overlay::Tabs(location.tab).key(
            b"r",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            reorder,
        );
        assert!(next.is_none());
        assert!(matches!(
            cmd,
            Some(KeyCommand::BeginRename(Some(tab))) if tab == location.tab
        ));

        let plugins = vec![PluginCommand {
            plugin_id: "community.helper".into(),
            plugin_name: "Helper".into(),
            action_id: "refresh".into(),
            title: "Refresh status".into(),
            can_launch: false,
        }];
        let mut recorded = Vec::new();
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, cmd) = palette.key(
            b"Refresh",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            reorder,
        );
        assert!(cmd.is_none());
        let (next, cmd) = palette.unwrap().key(
            b"\r",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            reorder,
        );
        assert!(next.is_none());
        assert_eq!(recorded, vec!["plugin:community.helper:refresh"]);
        assert!(matches!(
            cmd,
            Some(KeyCommand::InvokePlugin { ref plugin_id, ref action_id, ref title })
                if plugin_id == "community.helper"
                    && action_id == "refresh"
                    && title == "Refresh status"
        ));
    }

    #[test]
    fn command_palette_sorts_alphabetically_records_mru_and_renders_sections_and_highlights() {
        let (layout, location) = test_layout();
        let keymap = Keymap {
            naming: true,
            command_history: true,
            close: true,
            ..workspace_keymap()
        };
        let plugins = vec![PluginCommand {
            plugin_id: "corvid.agent-deck".into(),
            plugin_name: "Agent Deck".into(),
            action_id: "open_surface".into(),
            title: "Agents".into(),
            can_launch: false,
        }];

        // Empty query with no MRU sorts alphabetically by category then label.
        let ranked = ranked_palette_commands("", keymap, &plugins, &[]);
        let ordered: Vec<_> = ranked
            .iter()
            .map(|entry| format!("{}: {}", entry.item.category, entry.item.label))
            .collect();
        assert_eq!(
            ordered,
            vec![
                "Agent Deck: Agents",
                "Pane: Next pane",
                "Pane: Panes",
                "Pane: Restart pane",
                "Pane: Split down",
                "Pane: Split right",
                "Tab: New tab",
                "Tab: Next tab",
                "Tab: Previous tab",
                "Tab: Rename tab",
                "Tab: Tabs",
                "Terminal: Copy last command output",
                "Terminal: Previous command",
                "Workspace: Detach (keep terminals running)",
                "Workspace: End workspace…",
                "Workspace: Switch workspace",
            ]
        );

        // Fuzzy subsequence across category + label ("adag" -> Agent Deck: Agents).
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, cmd) = palette.key(
            b"adag",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |_| {},
            |_, _| None,
        );
        assert!(cmd.is_none());
        let palette = palette.unwrap();
        let viewport = Viewport::new(80, 12).unwrap();
        let ansi = palette.paint(
            &layout,
            location,
            keymap,
            Some("Ctrl+Shift+P"),
            &plugins,
            &[],
            viewport,
            &TitleMotion::default(),
        );
        // Selected row uses inverted background + bold/underline fuzzy match highlight.
        assert!(ansi.contains("\x1b[0;7;1;4m"));
        assert!(!ansi.contains("Recently used"));
        let mut parser = vt100::Parser::new(viewport.rows, viewport.cols, 0);
        parser.process(ansi.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("╭"));
        assert!(screen.contains("╰"));
        assert!(screen.contains("[Ctrl+Shift+P]"));
        assert!(screen.contains("Agent Deck: Agents"));
        assert!(!screen.contains("[1;4m"));

        // Empty query with MRU shows "Recently used" and grouped category/plugin headers.
        let recent = vec!["core:previous-prompt".to_owned()];
        let empty_palette = Overlay::open(Kind::Commands, &layout, location);
        let empty_viewport = Viewport::new(80, 22).unwrap();
        let empty_ansi = empty_palette.paint(
            &layout,
            location,
            keymap,
            None,
            &plugins,
            &recent,
            empty_viewport,
            &TitleMotion::default(),
        );
        let mut parser = vt100::Parser::new(empty_viewport.rows, empty_viewport.cols, 0);
        parser.process(empty_ansi.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("Recently used"));
        assert!(screen.contains("Plugin · Agent Deck"));
        assert!(screen.contains("Pane"));
        assert!(screen.contains("[Ctrl+] ?]"));
        assert!(screen.contains("▸ Terminal: Previous command"));

        // End workspace records MRU only when confirmed, not when canceled.
        let mut recorded = Vec::new();
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, _) = palette.key(
            b"End workspace",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        let (confirm, cmd) = palette.unwrap().key(
            b"\r",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        assert!(cmd.is_none());
        assert!(recorded.is_empty());

        let (closed, cmd) = confirm.unwrap().key(
            b"\x1b",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        assert!(closed.is_none());
        assert!(cmd.is_none());
        assert!(recorded.is_empty());

        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, _) = palette.key(
            b"End workspace",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        let (confirm, _) = palette.unwrap().key(
            b"\r",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        let (closed, cmd) = confirm.unwrap().key(
            b"\r",
            &layout,
            location,
            keymap,
            &plugins,
            &[],
            |id| recorded.push(id.to_owned()),
            |_, _| None,
        );
        assert!(closed.is_none());
        assert!(matches!(cmd, Some(KeyCommand::End(_))));
        assert_eq!(recorded, vec!["core:end-workspace"]);
    }

    #[test]
    fn command_palette_supports_new_tab_compact_mode_navigation_mouse_and_csi_u() {
        let (layout, location) = test_layout();
        let keymap = Keymap {
            naming: true,
            command_history: true,
            close: true,
            ..workspace_keymap()
        };

        // "New tab" dispatches TabCommand::Create (not Tabs overlay) in workspace_ui mode.
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, _) = palette.key(
            b"New tab",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        let (next, cmd) = palette.unwrap().key(
            b"\x1b[13;1u", // CSI-u Enter
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        assert!(next.is_none());
        assert!(matches!(cmd, Some(KeyCommand::Tab(TabCommand::Create))));

        // Compact viewport renders safely without box overflow.
        let tiny = Viewport::new(30, 6).unwrap();
        let tiny_ansi = Overlay::open(Kind::Commands, &layout, location).paint(
            &layout,
            location,
            keymap,
            Some("Alt+P"),
            &[],
            &[],
            tiny,
            &TitleMotion::default(),
        );
        assert!(!tiny_ansi.contains('╭'));
        let mut parser = vt100::Parser::new(tiny.rows, tiny.cols, 0);
        parser.process(tiny_ansi.as_bytes());
        assert!(parser.screen().contents().contains("CORVID COMMANDS"));

        // Ctrl+P wraps from 0 to last item, Ctrl+N wraps back to 0; Ctrl+W/Ctrl+U edit query.
        let count = ranked_palette_commands("", keymap, &[], &[]).len();
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let (palette, _) = palette.key(
            b"\x1b[112;5u", // CSI-u Ctrl+P
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        match palette.as_ref().unwrap() {
            Overlay::List { index, .. } => assert_eq!(*index, count - 1),
            _ => panic!("expected list overlay"),
        }
        let (palette, _) = palette.unwrap().key(
            b"\x1b[110;5u", // CSI-u Ctrl+N
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        match palette.as_ref().unwrap() {
            Overlay::List { index, .. } => assert_eq!(*index, 0),
            _ => panic!("expected list overlay"),
        }
        let (palette, _) = palette.unwrap().key(
            b"split right",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        let (palette, _) = palette.unwrap().key(
            b"\x1b[127;3u", // CSI-u Alt+Backspace
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        match palette.as_ref().unwrap() {
            Overlay::List { query, .. } => assert_eq!(query, "split "),
            _ => panic!("expected list overlay"),
        }
        let (palette, _) = palette.unwrap().key(
            b"\x1b[117;5u", // CSI-u Ctrl+U
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        match palette.as_ref().unwrap() {
            Overlay::List { query, .. } => assert!(query.is_empty()),
            _ => panic!("expected list overlay"),
        }

        // Key-release CSI-u events are ignored; CSI-u Esc closes palette.
        let (palette, _) = palette.unwrap().key(
            b"\x1b[27;1:3u",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        assert!(palette.is_some());
        let (closed, _) = palette.unwrap().key(
            b"\x1b[27u",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            |_, _| None,
        );
        assert!(closed.is_none());

        // Mouse wheel scrolls selection; click on command row executes it; click outside closes.
        let viewport = Viewport::new(80, 24).unwrap();
        let geom = palette_geometry(viewport);
        let palette = Overlay::open(Kind::Commands, &layout, location);
        let wheel_down = Mouse {
            x: geom.box_rect.x + 2,
            y: geom.list_start_row,
            button: 65,
            press: true,
        };
        let (palette, _) = palette.mouse(wheel_down, viewport, location, keymap, &[], &[], |_| {});
        match palette.as_ref().unwrap() {
            Overlay::List { index, .. } => assert_eq!(*index, 1),
            _ => panic!("expected list overlay"),
        }

        let click_first_item = Mouse {
            x: geom.box_rect.x + 4,
            // Row 0 is the "Pane" section header; row 1 is "Next pane".
            y: geom.list_start_row + 1,
            button: 0,
            press: true,
        };
        let (next, cmd) = palette.unwrap().mouse(
            click_first_item,
            viewport,
            location,
            keymap,
            &[],
            &[],
            |_| {},
        );
        assert!(next.is_none());
        assert!(matches!(cmd, Some(KeyCommand::Tab(TabCommand::NextPane))));

        let outside = Mouse {
            x: 0,
            y: 0,
            button: 0,
            press: true,
        };
        let (closed, cmd) = Overlay::open(Kind::Commands, &layout, location).mouse(
            outside,
            viewport,
            location,
            keymap,
            &[],
            &[],
            |_| {},
        );
        assert!(closed.is_none());
        assert!(cmd.is_none());
    }

    #[test]
    fn mouse_button_press_and_release_matching() {
        // Left, middle, right presses (with and without Shift/Alt/Ctrl modifiers).
        for code in [0u8, 1, 2, 4, 8, 16, 28, 29, 30] {
            let press = Mouse::parse(format!("\x1b[<{code};5;4M").as_bytes()).unwrap();
            assert!(press.is_button_press(), "code {code} should be a press");
            assert_eq!(press.button_code(), code & 3);

            let release = Mouse::parse(format!("\x1b[<{code};5;4m").as_bytes()).unwrap();
            assert!(!release.is_button_press());
            assert!(release.is_release_of(press.button_code()));
        }

        // Legacy-style release code 3 matches any button.
        let generic_release = Mouse::parse(b"\x1b[<3;5;4m").unwrap();
        assert!(!generic_release.is_button_press());
        assert!(generic_release.is_release_of(0));
        assert!(generic_release.is_release_of(2));

        // Release code 3 with press 'M' is not a button press.
        assert!(!Mouse::parse(b"\x1b[<3;5;4M").unwrap().is_button_press());

        // Motion (32+) and wheel (64+) are not button presses or releases.
        assert!(!Mouse::parse(b"\x1b[<32;5;4M").unwrap().is_button_press());
        assert!(!Mouse::parse(b"\x1b[<35;5;4M").unwrap().is_button_press());
        assert!(!Mouse::parse(b"\x1b[<64;5;4M").unwrap().is_button_press());
        assert!(!Mouse::parse(b"\x1b[<65;5;4M").unwrap().is_button_press());
        assert!(!Mouse::parse(b"\x1b[<32;5;4m").unwrap().is_release_of(0));
        assert!(!Mouse::parse(b"\x1b[<64;5;4m").unwrap().is_release_of(0));
    }
}
