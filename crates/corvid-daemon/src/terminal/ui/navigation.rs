use std::borrow::Cow;
use std::fmt::Write;
use std::ops::Range;
use std::sync::Arc;

use corvid_core::Viewport;
use corvid_core::layout::{Axis, CloseTarget, Layout, Location, Node, TabPlacement};
use corvid_core::navigation::{
    Direction, RankedCommand, Rect, WorkspaceCommand, launcher_hint, pane_mode_hint, rank_commands,
    tab_mode_hint,
};
use corvid_extension_host::PluginLauncherItemState;
use corvid_protocol::wire::WheelEncoding;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use super::keys::{KeyCommand, Keymap, TabCommand, shortcut_keys};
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
    Launcher {
        title: String,
        index: usize,
        items: Vec<PluginLauncherItemState>,
    },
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
        if matches!(bytes, b"\x1b" | b"\x03") {
            return (None, None);
        }
        let unfocused = |command| (None, Some(command));
        match self {
            Self::Tabs(tab) => {
                tab_keys(shortcut_keys(bytes), layout, location, keymap, tab, reorder)
            }
            Self::Panes(pane) => pane_keys(shortcut_keys(bytes), layout, location, keymap, pane),
            Self::Launcher {
                title,
                index,
                items,
            } => launcher_keys(bytes, keymap, title, index, items),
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
                                    let cmd = &ranked.item;
                                    match cmd.choice {
                                        Choice::Command(key) => {
                                            if let Some(command) = keymap.command(&[key]) {
                                                record_recent(&cmd.id);
                                                return (None, Some(command));
                                            }
                                            return (None, None);
                                        }
                                        Choice::PreviousTab => {
                                            record_recent(&cmd.id);
                                            return (
                                                None,
                                                Some(KeyCommand::Tab(TabCommand::Previous)),
                                            );
                                        }
                                        Choice::NextTab => {
                                            record_recent(&cmd.id);
                                            return (None, Some(KeyCommand::Tab(TabCommand::Next)));
                                        }
                                        Choice::RenameTab => {
                                            record_recent(&cmd.id);
                                            return (
                                                None,
                                                Some(KeyCommand::BeginRename(Some(location.tab))),
                                            );
                                        }
                                        Choice::Plugin(idx) => {
                                            if let Some(plugin) = plugin_commands.get(idx) {
                                                record_recent(&cmd.id);
                                                return (
                                                    None,
                                                    Some(KeyCommand::InvokePlugin {
                                                        plugin_id: plugin.plugin_id.clone(),
                                                        action_id: plugin.action_id.clone(),
                                                        title: plugin.title.clone(),
                                                    }),
                                                );
                                            }
                                            return (None, None);
                                        }
                                        Choice::PreviousCommand => {
                                            record_recent(&cmd.id);
                                            return (None, Some(KeyCommand::PreviousCommand));
                                        }
                                        Choice::CopyLastOutput => {
                                            record_recent(&cmd.id);
                                            return (None, Some(KeyCommand::CopyLastOutput));
                                        }
                                        Choice::EndWorkspace => {
                                            return (
                                                Some(Self::ConfirmWorkspace(location.workspace)),
                                                None,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    b"\x1b[A" | b"\x1bOA" => {
                        index = index.saturating_sub(1);
                        moved = true;
                    }
                    b"\x1b[B" | b"\x1bOB" => {
                        index = (index + 1).min(items.len().saturating_sub(1));
                        moved = true;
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
                let mut all_lines = vec![
                    StyledLine::inverted("CORVID COMMANDS · ↑/↓ Choose · Enter Run · Esc Cancel"),
                    StyledLine::plain(format!("Search: {query}")),
                ];
                let items =
                    ranked_palette_commands(query, keymap, plugin_commands, recent_commands);
                let recent_count = items
                    .iter()
                    .take_while(|entry| entry.matched.recent)
                    .count();
                let show_sections = query.trim().is_empty() && recent_count > 0;
                let clamped_index = (*index).min(items.len().saturating_sub(1));
                let mut body_lines = Vec::new();
                let mut selected_visual_row = 0;
                if items.is_empty() {
                    body_lines.push(StyledLine::dim("  No matching commands"));
                } else {
                    if show_sections {
                        body_lines.push(StyledLine::dim("  Recently used"));
                    }
                    for (row, entry) in items.iter().enumerate() {
                        if show_sections && row == recent_count {
                            body_lines.push(StyledLine::dim("  Other commands"));
                        }
                        if row == clamped_index {
                            selected_visual_row = body_lines.len();
                        }
                        body_lines.push(command_styled_line(entry, row == clamped_index));
                    }
                }
                let visible = usize::from(outer.rows.get()).saturating_sub(all_lines.len() + 1);
                if visible > 0 && !body_lines.is_empty() {
                    let start = if clamped_index == 0 && selected_visual_row < visible {
                        0
                    } else {
                        selected_visual_row
                            .saturating_sub(visible / 2)
                            .min(body_lines.len().saturating_sub(visible))
                    };
                    all_lines.extend(body_lines.into_iter().skip(start).take(visible));
                }
                return paint_styled_lines(outer, &all_lines);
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
            Self::Launcher {
                title,
                index,
                items,
            } => {
                lines.push(format!("{title} · {}", launcher_hint(keymap.panes)));
                if items.is_empty() {
                    lines.push("  (No launchable items provided)".into());
                } else {
                    lines.extend(items.iter().enumerate().map(|(row, item)| {
                        let preview = item
                            .detail
                            .clone()
                            .or_else(|| (!item.argv.is_empty()).then(|| item.argv.join(" ")));
                        let prefix = if row == *index { '>' } else { ' ' };
                        match preview {
                            Some(cmd) if cmd != item.label => {
                                format!("{prefix} {} ({cmd})", item.label)
                            }
                            _ => format!("{prefix} {}", item.label),
                        }
                    }));
                }
            }
            Self::ConfirmWorkspace(_) => {
                lines.push("End the current workspace and its terminals?".into());
                lines.push("Enter End terminals · Esc Cancel".into());
            }
        }
        paint_lines(outer, &lines)
    }
}

fn launcher_keys(
    bytes: &[u8],
    keymap: Keymap,
    title: String,
    mut index: usize,
    items: Vec<PluginLauncherItemState>,
) -> (Option<Overlay>, Option<KeyCommand>) {
    let count = items.len();
    if count == 0 {
        return (None, None);
    }
    index = index.min(count - 1);
    let selected = &items[index];
    let make_command = |axis| {
        if !corvid_protocol::valid_launcher_argv(&selected.argv) {
            return None;
        }
        Some(KeyCommand::Tab(TabCommand::Launch {
            launch: crate::terminal::Launch {
                argv: selected.argv.iter().map(std::ffi::OsString::from).collect(),
                display_label: Some(selected.label.clone()),
                use_shell_env: true,
                ..Default::default()
            },
            axis,
        }))
    };
    if matches!(bytes, b"\r" | b"\n") {
        return (None, make_command(None));
    }
    match bytes {
        b"\x1b[A" | b"\x1bOA" => index = index.saturating_sub(1),
        b"\x1b[B" | b"\x1bOB" => index = (index + 1).min(count - 1),
        _ => {
            for key in shortcut_keys(bytes) {
                match key {
                    b'k' => index = index.saturating_sub(1),
                    b'j' => index = (index + 1).min(count - 1),
                    b'r' if keymap.panes => {
                        return (None, make_command(Some(Axis::Horizontal)));
                    }
                    b'd' if keymap.panes => {
                        return (None, make_command(Some(Axis::Vertical)));
                    }
                    _ => {}
                }
            }
        }
    }
    (
        Some(Overlay::Launcher {
            title,
            index,
            items,
        }),
        None,
    )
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
                shortcut: cmd.leader_key,
                choice: Choice::Plugin(index),
            });
        }
    }
    if keymap.panes {
        commands.extend([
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
        commands.push(PaletteCommand {
            id: "core:end-workspace".into(),
            category: "Workspace".into(),
            label: "End workspace…".into(),
            shortcut: None,
            choice: Choice::EndWorkspace,
        });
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

fn command_styled_line(entry: &RankedCommand<PaletteCommand>, selected: bool) -> StyledLine {
    let cmd = &entry.item;
    let mut spans = vec![StyledSpan {
        text: if selected { "> " } else { "  " }.to_owned(),
        style: SpanStyle::Normal,
    }];
    if !cmd.category.is_empty() {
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
    }
    push_highlighted_spans(
        &mut spans,
        &cmd.label,
        &entry.matched.label_matches,
        SpanStyle::Normal,
    );
    if let Some(key) = cmd.shortcut {
        spans.push(StyledSpan {
            text: format!("  [{key}]"),
            style: SpanStyle::Dim,
        });
    }
    StyledLine {
        invert_line: false,
        spans,
    }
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
    fn keymap_dispatches_plugin_leader_for_ascii_and_dubeolsik_with_core_precedence() {
        let keymap = workspace_keymap();
        let plugin_commands = vec![crate::plugins::LeaderCommand {
            plugin_id: "corvid.ai-agents".into(),
            action_id: "launch_agent".into(),
            title: "Launch agent".into(),
            leader_key: 'a',
        }];
        let conflicting = vec![
            crate::plugins::LeaderCommand {
                plugin_id: "corvid.ai-agents".into(),
                action_id: "launch_agent".into(),
                title: "Launch agent".into(),
                leader_key: 'a',
            },
            crate::plugins::LeaderCommand {
                plugin_id: "corvid.conflict".into(),
                action_id: "conflict".into(),
                title: "Should not override core d".into(),
                leader_key: 'd',
            },
        ];
        let _ = &plugin_commands;
        assert!(matches!(
            keymap.command_with_plugins(b"a", &conflicting),
            Some(KeyCommand::InvokeLeaderPlugin { ref plugin_id, ref action_id })
                if plugin_id == "corvid.ai-agents" && action_id == "launch_agent"
        ));
        assert!(matches!(
            keymap.command_with_plugins("ㅁ".as_bytes(), &conflicting),
            Some(KeyCommand::InvokeLeaderPlugin { ref plugin_id, .. })
                if plugin_id == "corvid.ai-agents"
        ));
        assert!(matches!(
            keymap.command_with_plugins(b"d", &conflicting),
            Some(KeyCommand::Detach)
        ));
        assert!(keymap.command_with_plugins(b"a", &[]).is_none());
        // Removed tab-level leader shortcuts no longer dispatch directly in workspace_ui mode.
        assert!(keymap.command_with_plugins(b".", &[]).is_none());
        assert!(keymap.command_with_plugins(b"[", &[]).is_none());
        assert!(keymap.command_with_plugins(b"]", &[]).is_none());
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
            leader_key: None,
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
            leader_key: None,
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
                "Pane: Panes",
                "Pane: Split down",
                "Pane: Split right",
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
            &plugins,
            &[],
            viewport,
            &TitleMotion::default(),
        );
        // Must contain SGR highlight sequences and never leak raw "[1;4m" text without ESC.
        assert!(ansi.contains("\x1b[0;1;4m"));
        assert!(!ansi.contains("Recently used"));
        let mut parser = vt100::Parser::new(viewport.rows, viewport.cols, 0);
        parser.process(ansi.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("Agent Deck: Agents"));
        assert!(!screen.contains("[1;4m"));

        // Empty query with MRU shows "Recently used" and "Other commands" sections.
        let recent = vec!["core:previous-prompt".to_owned()];
        let empty_palette = Overlay::open(Kind::Commands, &layout, location);
        let empty_viewport = Viewport::new(80, 14).unwrap();
        let empty_ansi = empty_palette.paint(
            &layout,
            location,
            keymap,
            &plugins,
            &recent,
            empty_viewport,
            &TitleMotion::default(),
        );
        let mut parser = vt100::Parser::new(empty_viewport.rows, empty_viewport.cols, 0);
        parser.process(empty_ansi.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("Recently used"));
        assert!(screen.contains("Other commands"));
        assert!(screen.contains("> Terminal: Previous command"));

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
    fn plugin_launcher_overlay_navigates_and_launches() {
        let (layout, location) = test_layout();
        let keymap = workspace_keymap();
        let reorder = |_, _| None;
        let items = vec![
            PluginLauncherItemState {
                id: "claude".into(),
                label: "Claude Code".into(),
                detail: Some("claude".into()),
                argv: vec!["claude".into()],
            },
            PluginLauncherItemState {
                id: "aider".into(),
                label: "Aider".into(),
                detail: Some("aider --yes".into()),
                argv: vec!["aider".into(), "--yes".into()],
            },
        ];

        let make_overlay = || Overlay::Launcher {
            title: "Launch agent".into(),
            index: 0,
            items: items.clone(),
        };

        let (next, cmd) = make_overlay().key(
            b"\x1b[B",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            reorder,
        );
        assert!(cmd.is_none());
        let overlay = next.expect("overlay remains open");

        let (next, cmd) = overlay.key(b"\r", &layout, location, keymap, &[], &[], |_| {}, reorder);
        assert!(next.is_none());
        assert!(matches!(
            cmd,
            Some(KeyCommand::Tab(TabCommand::Launch { ref launch, axis: None }))
                if launch.argv == vec![std::ffi::OsString::from("aider"), "--yes".into()]
                    && launch.use_shell_env
        ));

        let (next, cmd) =
            make_overlay().key(b"r", &layout, location, keymap, &[], &[], |_| {}, reorder);
        assert!(next.is_none());
        assert!(matches!(
            cmd,
            Some(KeyCommand::Tab(TabCommand::Launch {
                ref launch,
                axis: Some(Axis::Horizontal)
            })) if launch.argv == vec![std::ffi::OsString::from("claude")]
        ));

        let (next, cmd) =
            make_overlay().key(b"d", &layout, location, keymap, &[], &[], |_| {}, reorder);
        assert!(next.is_none());
        assert!(matches!(
            cmd,
            Some(KeyCommand::Tab(TabCommand::Launch {
                ref launch,
                axis: Some(Axis::Vertical)
            })) if launch.argv == vec![std::ffi::OsString::from("claude")]
        ));

        let (next, cmd) = make_overlay().key(
            b"\x1b",
            &layout,
            location,
            keymap,
            &[],
            &[],
            |_| {},
            reorder,
        );
        assert!(next.is_none());
        assert!(cmd.is_none());

        let empty = Overlay::Launcher {
            title: "Empty".into(),
            index: 0,
            items: Vec::new(),
        };
        let (next, cmd) = empty.key(b"\r", &layout, location, keymap, &[], &[], |_| {}, reorder);
        assert!(next.is_none());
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
