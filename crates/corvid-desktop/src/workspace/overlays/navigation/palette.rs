use super::{Command, LeaderEntry, Overlay};
use crate::workspace::*;
use corvid_core::layout::Axis;
use corvid_core::navigation::{Direction, Rect, WorkspaceCommand};
use corvid_core::shortcuts::dubeolsik_key;
use corvid_extension_host::{ActionOrigin, PluginPermission, PluginScope};

const MAX_RECENT_COMMANDS: usize = 32;

impl WorkspaceView {
    pub(in crate::workspace) fn leader_entries(&self) -> Vec<LeaderEntry> {
        let mut items = vec![LeaderEntry::Core(WorkspaceCommand::Workspaces)];
        if self.navigation_target().is_some() {
            items.extend([
                LeaderEntry::Core(WorkspaceCommand::Tabs),
                LeaderEntry::Core(WorkspaceCommand::Panes),
            ]);
            if self.session.as_ref().is_some_and(|session| {
                !session.ui().direct_mode
                    && session.ui().connected
                    && session.ui().create_view_launch_supported
            }) {
                for entry in self.extensions.leader_commands() {
                    if let Some(key) = &entry.leader_key {
                        items.push(LeaderEntry::Plugin {
                            plugin_id: entry.plugin_id.clone(),
                            action_id: entry.action_id.clone(),
                            title: entry.title.clone(),
                            key: key.clone(),
                        });
                    }
                }
            }
        }
        items.push(LeaderEntry::Core(WorkspaceCommand::Commands));
        if self.terminal.is_some()
            && self
                .session
                .as_ref()
                .is_none_or(|session| !session.ui().direct_mode)
        {
            items.push(LeaderEntry::Core(WorkspaceCommand::Detach));
        }
        items
    }

    pub(in crate::workspace) fn commands(&self, query: &str) -> Vec<Command> {
        use Command::*;
        let mut items = vec![
            Workspace(WorkspaceCommand::Workspaces),
            NewWorkspace,
            NewWindow,
            CloseWindow,
            Quit,
            Settings,
            Plugins,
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
        for entry in self.extensions.command_entries() {
            let local_supported = self
                .extensions
                .plugins()
                .iter()
                .find(|plugin| plugin.manifest.id == entry.plugin_id)
                .is_some_and(|plugin| plugin.manifest.supports_scope(PluginScope::Local));
            if !local_supported
                || self
                    .extensions
                    .authorize_action(&entry.plugin_id, ActionOrigin::Command)
                    .is_err()
            {
                continue;
            }
            let needs_launch_pane = self
                .extensions
                .has_permission(&entry.plugin_id, PluginPermission::ActionLaunchPane);
            if needs_launch_pane && !can_launch_pane {
                continue;
            }
            items.push(Plugin {
                plugin_id: entry.plugin_id.clone(),
                plugin_name: entry.plugin_name.clone(),
                action_id: entry.action_id.clone(),
                title: entry.title.clone(),
                leader_key: entry.leader_key.clone(),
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
        if self.navigation_target().is_some() {
            items.extend([
                Workspace(WorkspaceCommand::Tabs),
                Workspace(WorkspaceCommand::Panes),
                PreviousTab,
                NextTab,
            ]);
            if self
                .session
                .as_ref()
                .is_some_and(|session| session.ui().inventory_ready)
            {
                items.push(RenameTab);
            }
        }
        rank_commands(items, query, &self.recent_commands)
    }

    pub(in crate::workspace) fn run_selected_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = if let Some(Overlay::Commands { query, index, .. }) = &self.navigation {
            self.commands(query).get(*index).cloned()
        } else {
            None
        };
        if let Some(command) = command {
            self.run_command(command, window, cx);
        }
    }

    pub(in crate::workspace) fn run_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use Command::*;
        if !matches!(command, Workspace(WorkspaceCommand::Commands)) {
            let id = command.palette_id();
            self.recent_commands.retain(|existing| existing != &id);
            self.recent_commands.insert(0, id);
            self.recent_commands.truncate(MAX_RECENT_COMMANDS);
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
                        },
                        window,
                        cx,
                    );
                }
            }
            Workspace(WorkspaceCommand::Panes) => {
                if let Some((selected, _)) = self.navigation_target() {
                    self.zoom_pane = false;
                    self.show_navigation(Overlay::Panes(selected), window, cx);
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
        }
        cx.notify();
    }
}

fn rank_commands(items: Vec<Command>, query: &str, recent: &[String]) -> Vec<Command> {
    let query = query.trim();
    let mut ranked: Vec<(i32, usize, usize, Command)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(order, command)| {
            let score = command_fuzzy_score(query, command.category(), command.label())?;
            let recency = recent
                .iter()
                .position(|id| id == &command.palette_id())
                .unwrap_or(usize::MAX);
            Some((score, recency, order, command))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    ranked.into_iter().map(|(_, _, _, cmd)| cmd).collect()
}

fn command_fuzzy_score(query: &str, category: &str, label: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let query_lower = query.to_lowercase();
    let full = format!("{category}: {label}");
    let label_score = fuzzy_subsequence_score(&query_lower, label).map(|score| score + 100);
    let full_score = fuzzy_subsequence_score(&query_lower, &full);
    match (label_score, full_score) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn fuzzy_subsequence_score(query_lower: &str, target: &str) -> Option<i32> {
    let target_lower = target.to_lowercase();
    if target_lower.starts_with(query_lower) {
        return Some(1000 - (target_lower.len() as i32 - query_lower.len() as i32).min(200));
    }
    if let Some(pos) = target_lower.find(query_lower) {
        let boundary = pos == 0
            || target_lower[..pos]
                .chars()
                .next_back()
                .is_some_and(|ch| !ch.is_alphanumeric());
        return Some(if boundary { 700 } else { 500 } - (pos as i32).min(150));
    }
    let query_chars: Vec<char> = query_lower
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if query_chars.is_empty() {
        return Some(0);
    }
    let mut qi = 0;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    let mut prev_alnum = false;
    for (idx, ch) in target_lower.chars().enumerate() {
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
            qi += 1;
        }
        prev_alnum = is_alnum;
    }
    (qi == query_chars.len()).then_some(score)
}

pub(in crate::workspace) fn leader_entry_from_text(
    text: &str,
    extensions: &corvid_extension_host::ExtensionRegistry,
) -> Option<LeaderEntry> {
    let [suffix] = shortcuts::ime_key(text).as_bytes() else {
        return None;
    };
    leader_entry_for_char(char::from(*suffix), extensions)
}

pub(in crate::workspace) fn leader_entry_for_key(
    key: &gpui::Keystroke,
    extensions: &corvid_extension_host::ExtensionRegistry,
) -> Option<LeaderEntry> {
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
    leader_entry_for_char(char::from(*suffix), extensions)
}

fn leader_entry_for_char(
    ch: char,
    extensions: &corvid_extension_host::ExtensionRegistry,
) -> Option<LeaderEntry> {
    if let Some(cmd) = WorkspaceCommand::from_key(ch) {
        return Some(LeaderEntry::Core(cmd));
    }
    let mut key_buf = [0u8; 4];
    let key_str = ch.encode_utf8(&mut key_buf);
    extensions
        .leader_commands()
        .into_iter()
        .find(|entry| entry.leader_key.as_deref() == Some(key_str))
        .map(|entry| LeaderEntry::Plugin {
            plugin_id: entry.plugin_id.clone(),
            action_id: entry.action_id.clone(),
            title: entry.title.clone(),
            key: key_str.to_owned(),
        })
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

    fn sample_launcher_plugin() -> corvid_extension_host::DiscoveredPlugin {
        let manifest: corvid_extension_host::manifest::PluginManifest = serde_json::from_str(
            r#"{
                "schema_version": 1,
                "id": "corvid.ai-agents",
                "name": "AI Agents",
                "version": "0.17.0",
                "publisher": "corvid",
                "trust": "bundled",
                "kind": ["background-service"],
                "scope": ["local", "remote"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "corvid-ai-agents" },
                "permissions": ["ui.commands"],
                "contributions": {
                    "commands": [
                        {
                            "id": "launch-agent",
                            "title": "Launch agent",
                            "action": "launch_agent",
                            "leader_key": "a"
                        }
                    ]
                }
            }"#,
        )
        .expect("valid test plugin manifest");
        corvid_extension_host::DiscoveredPlugin {
            manifest,
            root_dir: std::path::PathBuf::new(),
            executable: None,
        }
    }

    #[test]
    fn leader_commands_match_korean_key_positions() {
        let empty_ext = corvid_extension_host::ExtensionRegistry::from_discovered(Vec::new());
        let with_ai_agents = corvid_extension_host::ExtensionRegistry::from_discovered(vec![
            sample_launcher_plugin(),
        ]);
        for (stroke, command) in [
            ("w->ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("p->ᅦ", WorkspaceCommand::Panes),
            ("ㅇ", WorkspaceCommand::Detach),
            ("shift-/->?", WorkspaceCommand::Commands),
        ] {
            assert!(matches!(
                leader_entry_for_key(&Keystroke::parse(stroke).unwrap(), &empty_ext),
                Some(LeaderEntry::Core(c)) if c == command
            ));
        }
        // Without a launcher plugin, 'a' / 'ㅁ' do not match.
        assert!(leader_entry_for_key(&Keystroke::parse("a").unwrap(), &empty_ext).is_none());
        assert!(leader_entry_for_key(&Keystroke::parse("ㅁ").unwrap(), &empty_ext).is_none());

        // With a launcher plugin enabled, 'a' and Korean 'ㅁ' dynamically route to launch_agent.
        for stroke in ["a", "ㅁ"] {
            assert!(matches!(
                leader_entry_for_key(&Keystroke::parse(stroke).unwrap(), &with_ai_agents),
                Some(LeaderEntry::Plugin { plugin_id, action_id, .. })
                    if plugin_id == "corvid.ai-agents" && action_id == "launch_agent"
            ));
        }
        for stroke in ["k->ㅏ", "c->ㅊ", "shift-t->ㅆ", "ctrl-ㅅ", "t->한글"] {
            assert!(
                leader_entry_for_key(&Keystroke::parse(stroke).unwrap(), &with_ai_agents).is_none()
            );
        }
    }

    #[test]
    fn leader_text_maps_korean_ime_jamo_to_commands() {
        let with_ai_agents = corvid_extension_host::ExtensionRegistry::from_discovered(vec![
            sample_launcher_plugin(),
        ]);
        for (text, command) in [
            ("ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("ㅔ", WorkspaceCommand::Panes),
            ("ㅇ", WorkspaceCommand::Detach),
            ("?", WorkspaceCommand::Commands),
        ] {
            assert!(matches!(
                leader_entry_from_text(text, &with_ai_agents),
                Some(LeaderEntry::Core(c)) if c == command
            ));
        }
        assert!(matches!(
            leader_entry_from_text("ㅁ", &with_ai_agents),
            Some(LeaderEntry::Plugin { plugin_id, .. }) if plugin_id == "corvid.ai-agents"
        ));
        for text in ["ㅆ", "ㄱ", "ㅏ", "ㅊ", "한글", "", ".", "[", "]"] {
            assert!(leader_entry_from_text(text, &with_ai_agents).is_none());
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
    fn fuzzy_ranking_matches_category_subsequences_and_prioritizes_mru() {
        let items = vec![
            Command::NewWorkspace,
            Command::RenameTab,
            Command::Plugin {
                plugin_id: "corvid.agent-deck".into(),
                plugin_name: "Agent Deck".into(),
                action_id: "open_surface".into(),
                title: "Agents".into(),
                leader_key: None,
            },
            Command::Settings,
        ];

        // Empty query puts MRU commands first.
        let recent = vec![
            Command::Settings.palette_id(),
            "plugin:corvid.agent-deck:open_surface".to_owned(),
        ];
        let empty = rank_commands(items.clone(), "", &recent);
        assert_eq!(empty[0].label(), "Settings");
        assert_eq!(empty[1].label(), "Agents");

        // Subsequence and category+title matching.
        let deck = rank_commands(items.clone(), "adag", &[]);
        assert_eq!(deck.len(), 1);
        assert_eq!(deck[0].label(), "Agents");

        let tab_rename = rank_commands(items, "rtab", &[]);
        assert_eq!(tab_rename.len(), 1);
        assert_eq!(tab_rename[0].label(), "Rename tab");
    }
}
