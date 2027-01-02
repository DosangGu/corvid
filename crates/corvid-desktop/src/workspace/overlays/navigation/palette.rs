use std::borrow::Cow;
use std::cell::Cell;

use super::{Command, CommandSource, Overlay};
use crate::workspace::*;
use corvid_core::layout::Axis;
use corvid_core::navigation::{Direction, RankedCommand, Rect, WorkspaceCommand, rank_commands};
use corvid_core::shortcuts::dubeolsik_key;
use corvid_extension_host::{ActionOrigin, PluginPermission, PluginScope};
use gpui::ScrollHandle;

impl WorkspaceView {
    pub(in crate::workspace) fn leader_entries(&self) -> Vec<WorkspaceCommand> {
        let mut items = vec![WorkspaceCommand::Workspaces];
        if self.navigation_target().is_some() {
            items.extend([WorkspaceCommand::Tabs, WorkspaceCommand::Panes]);
        }
        items.push(WorkspaceCommand::Commands);
        if self.terminal.is_some()
            && self
                .session
                .as_ref()
                .is_none_or(|session| !session.ui().direct_mode)
        {
            items.push(WorkspaceCommand::Detach);
        }
        items
    }

    pub(in crate::workspace) fn commands(
        &self,
        query: &str,
        cx: &App,
    ) -> Vec<RankedCommand<Command>> {
        use Command::*;
        let mut items = vec![
            Workspace(WorkspaceCommand::Workspaces),
            NewWorkspace,
            NewWindow,
            CloseWindow,
            Quit,
            Settings,
            Plugins,
            InstallStreamDeckPlugin,
            McpSetup {
                agent: "claude",
                title: "Connect Claude Code",
                connect: true,
            },
            McpSetup {
                agent: "claude",
                title: "Disconnect Claude Code",
                connect: false,
            },
            McpSetup {
                agent: "codex",
                title: "Connect Codex",
                connect: true,
            },
            McpSetup {
                agent: "codex",
                title: "Disconnect Codex",
                connect: false,
            },
            McpSetup {
                agent: "agy",
                title: "Connect Antigravity",
                connect: true,
            },
            McpSetup {
                agent: "agy",
                title: "Disconnect Antigravity",
                connect: false,
            },
        ];
        if self.session.as_ref().is_some_and(|s| s.ui().ssh_offline) {
            items.push(Reconnect);
        } else if self.terminal.is_none() {
            items.push(OpenTerminal);
        }
        let can_launch_pane = self.terminal.is_some()
            && self.session.as_ref().is_some_and(|s| {
                s.ui().connected && !s.ui().direct_mode && s.ui().create_view_launch_supported
            });
        let plugins = self.windows.plugin_snapshot();
        for entry in plugins.commands.iter() {
            let local_supported = plugins
                .registry
                .plugins()
                .iter()
                .find(|plugin| plugin.manifest.id == entry.plugin_id)
                .is_some_and(|plugin| plugin.manifest.supports_scope(PluginScope::Local));
            if !local_supported
                || plugins
                    .registry
                    .authorize_action(&entry.plugin_id, ActionOrigin::Command)
                    .is_err()
            {
                continue;
            }
            let needs_launch_pane = plugins
                .registry
                .has_permission(&entry.plugin_id, PluginPermission::ActionLaunchPane);
            if needs_launch_pane && !can_launch_pane {
                continue;
            }
            items.push(Plugin {
                plugin_id: entry.plugin_id.clone(),
                plugin_name: entry.plugin_name.clone(),
                action_id: entry.action_id.clone(),
                title: entry.title.clone(),
            });
        }
        if self.terminal.is_some() {
            items.extend([
                History(false),
                History(true),
                PreviousPrompt,
                CopyLastOutput,
                Zoom,
            ]);
            if self
                .session
                .as_ref()
                .is_none_or(|session| !session.ui().direct_mode)
            {
                items.push(Workspace(WorkspaceCommand::Detach));
            }
        }
        if let Some((selected, inventory)) = self.navigation_target() {
            items.extend([
                Workspace(WorkspaceCommand::Tabs),
                Workspace(WorkspaceCommand::Panes),
                PreviousTab,
                NextTab,
            ]);
            if crate::workspace::layout::tab_pane_count(
                &inventory,
                &selected.workspace_id,
                &selected.tab_id,
            ) > 1
            {
                items.extend([FlipSplitOrientation, SwapPanes]);
            }
            if self
                .session
                .as_ref()
                .is_some_and(|session| session.ui().inventory_ready)
            {
                items.push(RenameTab);
            }
        }
        let recent = cx
            .try_global::<CommandHistory>()
            .map_or(&[][..], CommandHistory::recent);
        rank_commands(
            items,
            query,
            recent,
            |cmd| Cow::Owned(cmd.palette_id()),
            Command::category,
            Command::label,
        )
    }

    pub(in crate::workspace) fn run_selected_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = if let Some(Overlay::Commands { query, index, .. }) = &self.navigation {
            let items = self.commands(query, cx);
            items
                .get((*index).min(items.len().saturating_sub(1)))
                .map(|entry| entry.item.clone())
        } else {
            None
        };
        if let Some(command) = command {
            self.run_command(command, CommandSource::Palette, window, cx);
        }
    }

    pub(in crate::workspace) fn run_command(
        &mut self,
        command: Command,
        source: CommandSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use Command::*;
        if let Some(id) = command.history_id(source)
            && cx.has_global::<CommandHistory>()
        {
            cx.global_mut::<CommandHistory>().record(&id);
        }
        self.dismiss_overlay(window, cx);
        match command {
            Workspace(WorkspaceCommand::Workspaces) => self.show_switcher(window, cx),
            Workspace(WorkspaceCommand::Tabs) => {
                if let Some((selected, _)) = self.navigation_target() {
                    self.show_navigation(
                        Overlay::Tabs {
                            workspace_id: selected.workspace_id,
                            tab_id: selected.tab_id,
                            scroll: ScrollHandle::new(),
                            revealed_index: Cell::new(None),
                        },
                        window,
                        cx,
                    );
                }
            }
            Workspace(WorkspaceCommand::Panes) => {
                if let Some((selected, _)) = self.navigation_target() {
                    self.zoom_pane = false;
                    self.show_navigation(
                        Overlay::Panes {
                            target: selected,
                            scroll: ScrollHandle::new(),
                            revealed_index: Cell::new(None),
                        },
                        window,
                        cx,
                    );
                }
            }
            PreviousTab => self.cycle_tab(true, window, cx),
            NextTab => self.cycle_tab(false, window, cx),
            RenameTab => self.open_naming(window, cx),
            PreviousPrompt => {
                if let Some(terminal) = &self.terminal {
                    terminal.update(cx, |view, cx| view.jump_previous_command(cx));
                }
            }
            CopyLastOutput => {
                if let Some(terminal) = &self.terminal {
                    terminal.update(cx, |view, cx| view.copy_command_output(cx));
                }
            }
            Workspace(WorkspaceCommand::Commands) => self.open_commands_overlay(window, cx),
            Workspace(WorkspaceCommand::Detach) => {
                self.lifetime.stop_active();
                window.focus(&self.setup_focus, cx);
            }
            NewWorkspace => self.new_workspace(
                self.destination.clone().unwrap_or(Destination::Local),
                window,
                cx,
            ),
            NewWindow => self.new_window(cx),
            CloseWindow => self.windows.close_window(window, cx),
            Quit => self.windows.quit(cx),
            Settings => self.open_settings(
                crate::windows::settings::SettingsPage::Connections,
                window,
                cx,
            ),
            Plugins => self.open_plugins(window, cx),
            InstallStreamDeckPlugin => self.run_install_stream_deck_plugin(window, cx),
            McpSetup {
                agent,
                title,
                connect,
            } => self.run_mcp_setup(agent, title, connect, window, cx),
            Plugin {
                plugin_id,
                action_id,
                ..
            } => self.invoke_plugin_action(
                &plugin_id,
                &action_id,
                corvid_extension_host::ActionOrigin::Command,
                window,
                cx,
            ),
            Reconnect => self.reconnect_ssh(window, cx),
            OpenTerminal => self.switch_to(
                self.destination.clone().unwrap_or(Destination::Local),
                AttachTarget::Default,
                window,
                cx,
            ),
            History(search) => {
                if let Some(terminal) = &self.terminal {
                    terminal.update(cx, |view, cx| view.open_history_command(search, cx));
                }
            }
            Zoom => self.zoom_pane = !self.zoom_pane,
            FlipSplitOrientation => self.flip_active_split_orientation(),
            SwapPanes => self.swap_active_pane(),
        }
        cx.notify();
    }
}

pub(super) fn command_row_dom_index(
    command_index: usize,
    query: &str,
    recent_count: usize,
) -> usize {
    if !query.trim().is_empty() || recent_count == 0 {
        return command_index;
    }
    if command_index < recent_count {
        command_index + 1
    } else {
        command_index + 2
    }
}

pub(in crate::workspace) fn leader_command_from_text(text: &str) -> Option<WorkspaceCommand> {
    let [suffix] = shortcuts::ime_key(text).as_bytes() else {
        return None;
    };
    WorkspaceCommand::from_key(char::from(*suffix))
}

pub(in crate::workspace) fn leader_command_for_key(
    key: &gpui::Keystroke,
) -> Option<WorkspaceCommand> {
    let text = key_text(key)?;
    let name = match (dubeolsik_key(text), key.key.as_bytes()) {
        (Some(_), _) if key.modifiers.shift => return None,
        (Some(_), [b'a'..=b'z']) => key.key.as_str(),
        (Some(mapped), _) => mapped,
        (None, _) => text,
    };
    let [suffix] = name.as_bytes() else {
        return None;
    };
    WorkspaceCommand::from_key(char::from(*suffix))
}

fn key_text(key: &gpui::Keystroke) -> Option<&str> {
    if key.modifiers.control || key.modifiers.platform || key.modifiers.alt {
        return None;
    }
    key.key_char
        .as_deref()
        .or_else(|| (key.key.chars().count() == 1).then_some(key.key.as_str()))
}

pub(in crate::workspace) fn direction(key: &str) -> Option<Direction> {
    Some(match key {
        "left" => Direction::Left,
        "right" => Direction::Right,
        "up" => Direction::Up,
        "down" => Direction::Down,
        _ => return None,
    })
}

pub(in crate::workspace) fn pane_direction(key: &str) -> Option<Direction> {
    match key {
        "h" => Some(Direction::Left),
        "j" => Some(Direction::Down),
        "k" => Some(Direction::Up),
        "l" => Some(Direction::Right),
        _ => direction(key),
    }
}

pub(in crate::workspace) fn pane_rects<'a>(
    tab: &'a TabState,
    index: usize,
    region: Rect,
    panes: &mut Vec<(&'a str, Rect)>,
) {
    match tab.nodes.get(index).and_then(|node| node.body.as_ref()) {
        Some(Node::PaneId(id)) => panes.push((id, region)),
        Some(Node::Split(split)) => {
            let axis = if split.axis == SplitAxis::Vertical as i32 {
                Axis::Vertical
            } else {
                Axis::Horizontal
            };
            for (index, &child) in split.children.iter().enumerate() {
                pane_rects(
                    tab,
                    child as usize,
                    region.split(axis, index, split.children.len()),
                    panes,
                );
            }
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::collect_panes;
    use super::*;
    use crate::ui::text_input::{InputFilter, TextBuffer};
    use gpui::Keystroke;

    #[test]
    fn leader_commands_match_korean_key_positions() {
        for (stroke, command) in [
            ("w->ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("p->ᅦ", WorkspaceCommand::Panes),
            ("ㅇ", WorkspaceCommand::Detach),
            ("shift-/->?", WorkspaceCommand::Commands),
        ] {
            assert_eq!(
                leader_command_for_key(&Keystroke::parse(stroke).unwrap()),
                Some(command)
            );
        }
        // 'a' / 'ㅁ' are no longer bound to a leader plugin shortcut.
        assert!(leader_command_for_key(&Keystroke::parse("a").unwrap()).is_none());
        assert!(leader_command_for_key(&Keystroke::parse("ㅁ").unwrap()).is_none());
        for stroke in ["k->ㅏ", "c->ㅊ", "shift-t->ㅆ", "ctrl-ㅅ", "t->한글"] {
            assert!(leader_command_for_key(&Keystroke::parse(stroke).unwrap()).is_none());
        }
    }

    #[test]
    fn leader_text_maps_korean_ime_jamo_to_commands() {
        for (text, command) in [
            ("ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("ㅔ", WorkspaceCommand::Panes),
            ("ㅇ", WorkspaceCommand::Detach),
            ("?", WorkspaceCommand::Commands),
        ] {
            assert_eq!(leader_command_from_text(text), Some(command));
        }
        for text in ["ㅁ", "ㅆ", "ㄱ", "ㅏ", "ㅊ", "한글", "", ".", "[", "]"] {
            assert!(leader_command_from_text(text).is_none());
        }
    }

    #[test]
    fn command_search_keeps_korean_text() {
        let mut buf = TextBuffer::new(256, InputFilter::NoControl, false);
        buf.replace_text_in_range(None, "ㅅ");
        buf.replace_text_in_range(None, "한글");
        assert_eq!(buf.text(), "ㅅ한글");
    }

    #[test]
    fn collect_panes_preserves_split_tree_order_and_titles() {
        use corvid_protocol::wire::{LayoutNodeState, SplitState};

        let tab = TabState {
            tab_id: "tab-1".into(),
            label: "Main".into(),
            nodes: vec![
                LayoutNodeState {
                    body: Some(Node::Split(SplitState {
                        axis: SplitAxis::Horizontal as i32,
                        children: vec![1, 2],
                    })),
                    ..Default::default()
                },
                LayoutNodeState {
                    title: "zsh".into(),
                    body: Some(Node::PaneId("p1".into())),
                    ..Default::default()
                },
                LayoutNodeState {
                    body: Some(Node::Split(SplitState {
                        axis: SplitAxis::Vertical as i32,
                        children: vec![3, 4],
                    })),
                    ..Default::default()
                },
                LayoutNodeState {
                    title: String::new(),
                    body: Some(Node::PaneId("p2".into())),
                    ..Default::default()
                },
                LayoutNodeState {
                    title: "codex".into(),
                    body: Some(Node::PaneId("p3".into())),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let entries = collect_panes(&tab);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].ordinal, 1);
        assert_eq!(entries[0].pane_id, "p1");
        assert_eq!(entries[0].title, "zsh");
        assert_eq!(entries[1].ordinal, 2);
        assert_eq!(entries[1].pane_id, "p2");
        assert_eq!(entries[1].title, "");
        assert_eq!(entries[2].ordinal, 3);
        assert_eq!(entries[2].pane_id, "p3");
        assert_eq!(entries[2].title, "codex");
    }

    #[test]
    fn command_shortcut_formats_workspace_and_tab_commands() {
        assert_eq!(
            Command::Workspace(WorkspaceCommand::Tabs).shortcut(),
            Some("Ctrl+] t".into())
        );
        assert_eq!(
            Command::Workspace(WorkspaceCommand::Workspaces).shortcut(),
            Some("Ctrl+] w".into())
        );
        assert_eq!(Command::RenameTab.shortcut(), Some("Ctrl+] t r".into()));
        assert_eq!(Command::NewWorkspace.shortcut(), None);
        assert_eq!(Command::Zoom.shortcut(), None);
    }

    #[test]
    fn fuzzy_ranking_matches_category_subsequences_sorts_alphabetically_and_prioritizes_mru() {
        let items = vec![
            Command::NewWorkspace,
            Command::RenameTab,
            Command::Plugin {
                plugin_id: "corvid.agent-deck".into(),
                plugin_name: "Agent Deck".into(),
                action_id: "open_surface".into(),
                title: "Agents".into(),
            },
            Command::Plugin {
                plugin_id: "corvid.ai-agents".into(),
                plugin_name: "AI Agents".into(),
                action_id: "launch-claude".into(),
                title: "Launch Claude Code".into(),
            },
            Command::Settings,
        ];

        let rank = |items: Vec<Command>, query: &str, recent: &[String]| {
            rank_commands(
                items,
                query,
                recent,
                |cmd| Cow::Owned(cmd.palette_id()),
                Command::category,
                Command::label,
            )
        };

        // Empty query puts MRU commands first, then sorts remaining by (category, label).
        let recent = vec![
            Command::Settings.palette_id(),
            "plugin:corvid.ai-agents:launch-claude".to_owned(),
        ];
        let empty = rank(items.clone(), "", &recent);
        assert_eq!(empty[0].item.label(), "Settings");
        assert!(empty[0].matched.recent);
        assert_eq!(empty[1].item.label(), "Launch Claude Code");
        assert!(empty[1].matched.recent);
        assert_eq!(empty[2].item.label(), "Agents");
        assert!(!empty[2].matched.recent);
        assert_eq!(empty[3].item.label(), "Rename tab");
        assert!(!empty[3].matched.recent);
        assert_eq!(empty[4].item.label(), "New workspace");
        assert!(!empty[4].matched.recent);

        // No MRU: strictly alphabetical by category then label.
        let alpha = rank(items.clone(), "", &[]);
        let labels: Vec<_> = alpha.iter().map(|entry| entry.item.label()).collect();
        assert_eq!(
            labels,
            vec![
                "Agents",
                "Launch Claude Code",
                "Settings",
                "Rename tab",
                "New workspace",
            ]
        );

        // Subsequence and category+title matching with highlight ranges.
        let claude = rank(items.clone(), "clau", &[]);
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].item.label(), "Launch Claude Code");

        let deck = rank(items.clone(), "adag", &[]);
        assert_eq!(deck.len(), 1);
        assert_eq!(deck[0].item.label(), "Agents");
        assert_eq!(deck[0].matched.category_matches, vec![0..1, 6..7]);
        assert_eq!(deck[0].matched.label_matches, vec![0..2]);

        let tab_rename = rank(items, "rtab", &[]);
        assert_eq!(tab_rename.len(), 1);
        assert_eq!(tab_rename[0].item.label(), "Rename tab");
    }

    #[test]
    fn command_row_dom_index_accounts_for_section_headers() {
        assert_eq!(command_row_dom_index(0, "", 2), 1);
        assert_eq!(command_row_dom_index(1, "", 2), 2);
        assert_eq!(command_row_dom_index(2, "", 2), 4);
        assert_eq!(command_row_dom_index(3, "", 2), 5);

        assert_eq!(command_row_dom_index(0, "", 0), 0);
        assert_eq!(command_row_dom_index(1, "set", 2), 1);
    }

    #[test]
    fn records_history_only_for_palette_invocations() {
        assert_eq!(
            Command::Workspace(WorkspaceCommand::Workspaces).history_id(CommandSource::Palette),
            Some("core:w".to_owned())
        );
        for action in [
            WorkspaceCommand::Workspaces,
            WorkspaceCommand::Tabs,
            WorkspaceCommand::Panes,
            WorkspaceCommand::Detach,
        ] {
            assert_eq!(
                Command::Workspace(action).history_id(CommandSource::Direct),
                None
            );
        }
        assert_eq!(
            Command::Workspace(WorkspaceCommand::Commands).history_id(CommandSource::Palette),
            None
        );

        assert_eq!(
            Command::Settings.history_id(CommandSource::Palette),
            Some("core:settings".to_owned())
        );
        assert_eq!(Command::Settings.history_id(CommandSource::Direct), None);

        let plugin = Command::Plugin {
            plugin_id: "corvid.agent-deck".into(),
            plugin_name: "Agent Deck".into(),
            action_id: "open_surface".into(),
            title: "Agents".into(),
        };
        assert_eq!(
            plugin.history_id(CommandSource::Palette),
            Some("plugin:corvid.agent-deck:open_surface".to_owned())
        );
        assert_eq!(plugin.history_id(CommandSource::Direct), None);

        let mcp = Command::McpSetup {
            agent: "agy",
            title: "Connect Antigravity",
            connect: true,
        };
        assert_eq!(mcp.category(), "MCP");
        assert_eq!(mcp.label(), "Connect Antigravity");
        assert_eq!(mcp.palette_id(), "mcp:connect:agy");
    }
}
