mod popover;

use super::*;
use corvid_core::agent::Provider;
use corvid_core::layout::Axis;
use corvid_core::navigation::{Direction, Rect, WorkspaceCommand};
use corvid_core::shortcuts::dubeolsik_key;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{AgentProvider, SplitPane, TabStep};

pub(super) enum Overlay {
    Commands {
        query: String,
        index: usize,
    },
    Agents {
        index: usize,
    },
    Tabs {
        workspace_id: String,
        tab_id: String,
    },
    Panes(ViewSelection),
}

impl Overlay {
    pub(super) fn highlighted_tab(&self, workspace: &str) -> Option<&str> {
        match self {
            Self::Tabs {
                workspace_id,
                tab_id,
            } if workspace_id == workspace => Some(tab_id),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(super) enum Command {
    Workspace(WorkspaceCommand),
    NewWorkspace,
    NewWindow,
    CloseWindow,
    Quit,
    Settings,
    Plugins,
    Plugin {
        plugin_id: String,
        action_id: String,
        title: String,
    },
    Reconnect,
    OpenTerminal,
    History(bool),
    PreviousPrompt,
    CopyLastOutput,
    Zoom,
}

impl Command {
    pub(super) fn label(&self) -> &str {
        match self {
            Self::Workspace(action) => action.label(),
            Self::NewWorkspace => "New workspace",
            Self::NewWindow => "New window",
            Self::CloseWindow => "Close window",
            Self::Quit => "Quit Corvid Desktop",
            Self::Settings => "Settings",
            Self::Plugins => "Plugins",
            Self::Plugin { title, .. } => title.as_str(),
            Self::Reconnect => "Reconnect",
            Self::OpenTerminal => "Open terminal",
            Self::History(false) => "Browse terminal history",
            Self::History(true) => "Search terminal history",
            Self::PreviousPrompt => "Previous command",
            Self::CopyLastOutput => "Copy last command output",
            Self::Zoom => "Expand or restore active pane",
        }
    }

    pub(super) fn shortcut(&self) -> Option<String> {
        match self {
            Self::Workspace(command) => Some(format!("Ctrl+] {}", command.key())),
            _ => None,
        }
    }
}

pub(super) struct PaneEntry {
    pub(super) ordinal: usize,
    pub(super) pane_id: String,
    pub(super) title: String,
}

impl WorkspaceView {
    pub(super) fn navigation_target(&self) -> Option<(ViewSelection, Arc<Inventory>)> {
        let ui = self.session.as_ref()?.ui();
        if !ui.can_write() || ui.changing {
            return None;
        }
        Some((ui.selected?, ui.inventory?))
    }

    pub(super) fn pane_highlight(&self, id: &str) -> bool {
        matches!(&self.navigation, Some(Overlay::Panes(target)) if target.pane_id == id)
    }

    pub(super) fn show_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_command(Command::Workspace(WorkspaceCommand::Commands), window, cx);
    }

    pub(super) fn toggle_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.leader || self.navigation.is_some() {
            self.dismiss_overlay(window, cx);
        } else {
            self.show_commands(window, cx);
        }
    }

    fn show_navigation(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation = Some(overlay);
        window.focus(&self.setup_focus, cx);
        cx.notify();
    }

    pub(super) fn leader_commands(&self) -> Vec<WorkspaceCommand> {
        let mut items = vec![WorkspaceCommand::Workspaces];
        if self.navigation_target().is_some() {
            items.extend([WorkspaceCommand::Tabs, WorkspaceCommand::Panes]);
            if self
                .session
                .as_ref()
                .is_some_and(|session| session.ui().create_view_agent_supported)
            {
                items.push(WorkspaceCommand::LaunchAgent);
            }
            if self.session.as_ref().is_some_and(|session| {
                session.ui().naming_supported && session.ui().inventory_ready
            }) {
                items.push(WorkspaceCommand::RenameTab);
            }
            items.extend([WorkspaceCommand::PreviousTab, WorkspaceCommand::NextTab]);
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

    pub(super) fn commands(&self, query: &str) -> Vec<Command> {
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
        if self.terminal.is_some() {
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.ui().connected && !s.ui().direct_mode)
            {
                items.extend(
                    self.extensions
                        .command_entries()
                        .iter()
                        .map(|entry| Plugin {
                            plugin_id: entry.plugin_id.clone(),
                            action_id: entry.action_id.clone(),
                            title: entry.title.clone(),
                        }),
                );
            }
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
            let agent_launch = self
                .session
                .as_ref()
                .is_some_and(|session| session.ui().create_view_agent_supported);
            items.extend(
                WorkspaceCommand::ALL
                    .into_iter()
                    .filter(|action| {
                        matches!(
                            action,
                            WorkspaceCommand::Tabs
                                | WorkspaceCommand::Panes
                                | WorkspaceCommand::PreviousTab
                                | WorkspaceCommand::NextTab
                                | WorkspaceCommand::RenameTab
                        ) || (agent_launch && matches!(action, WorkspaceCommand::LaunchAgent))
                    })
                    .map(Workspace),
            );
        }
        matching(items, query, |item| item.label())
    }

    pub(super) fn show_agent_launcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_command(
            Command::Workspace(WorkspaceCommand::LaunchAgent),
            window,
            cx,
        );
    }

    pub(super) fn launch_agent(
        &mut self,
        provider: Provider,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(wire) = wire_provider(provider) else {
            return;
        };
        self.error = None;
        self.dismiss_overlay(window, cx);
        self.create_agent(target, wire);
    }

    pub(super) fn run_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use Command::*;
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
            Workspace(WorkspaceCommand::LaunchAgent) => {
                if self.navigation_target().is_some() {
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.ui().create_view_agent_supported)
                    {
                        self.show_navigation(Overlay::Agents { index: 0 }, window, cx);
                    } else {
                        self.error = Some("Launch agent requires a newer daemon.".into());
                    }
                }
            }
            Workspace(WorkspaceCommand::PreviousTab) => self.cycle_tab(true, window, cx),
            Workspace(WorkspaceCommand::NextTab) => self.cycle_tab(false, window, cx),
            PreviousPrompt => {
                if !self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.ui().command_history_supported)
                {
                    self.error = Some("This daemon does not support command history.".into());
                } else if let Some(terminal) = &self.terminal {
                    terminal.update(cx, |view, cx| view.jump_previous_command(cx));
                }
            }
            CopyLastOutput => {
                if !self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.ui().command_history_supported)
                {
                    self.error = Some("This daemon does not support command history.".into());
                } else if let Some(terminal) = &self.terminal {
                    terminal.update(cx, |view, cx| view.copy_command_output(cx));
                }
            }
            Workspace(WorkspaceCommand::RenameTab) => self.open_naming(window, cx),
            Workspace(WorkspaceCommand::Commands) => self.show_navigation(
                Overlay::Commands {
                    query: String::new(),
                    index: 0,
                },
                window,
                cx,
            ),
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
            Settings => self.open_management(management::Page::Connections, window, cx),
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

    pub(super) fn set_leader(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.leader == active {
            return;
        }
        self.leader = active;
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |view, cx| view.set_leader_active(active, cx));
        }
    }

    pub(super) fn navigation_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let leader = key.modifiers == gpui::Modifiers::control() && key.key == "]";
        if self.navigation.is_none() && !self.leader {
            if leader {
                cx.stop_propagation();
                if !event.is_held {
                    if self
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.read(cx).has_marked_text())
                    {
                        shortcuts::complete_ime_composition(window, cx);
                    }
                    self.set_leader(true, cx);
                    cx.notify();
                }
            }
            return;
        }
        cx.stop_propagation();
        let name = shortcuts::key(key);
        if event.is_held
            && !matches!(name, "left" | "right" | "up" | "down" | "backspace")
            && !matches!(
                (&self.navigation, name),
                (Some(Overlay::Tabs { .. }), "h" | "l" | "[" | "]")
                    | (Some(Overlay::Panes(_)), "h" | "j" | "k" | "l")
            )
        {
            return;
        }
        if name == "escape" {
            self.dismiss_overlay(window, cx);
            return;
        }
        if self.leader {
            self.set_leader(false, cx);
            if leader {
                if let (Some(session), Some(view)) = (&self.session, &self.selected) {
                    for _ in 0..2 {
                        session.send(&view.pane_id, vec![corvid_core::KEY_LEADER], false);
                    }
                }
            } else if let Some(direction) = direction(name) {
                if let Some((view, _)) = self.navigation_target()
                    && let Some(target) = self.neighbor(&view, direction)
                {
                    self.select(target, false, window, cx);
                }
            } else if let Some(command) = workspace_command(key) {
                self.run_command(Command::Workspace(command), window, cx);
            }
            cx.notify();
            return;
        }
        let Some(overlay) = self.navigation.take() else {
            return;
        };
        if key.modifiers.modified()
            && matches!(
                overlay,
                Overlay::Tabs { .. } | Overlay::Panes(_) | Overlay::Agents { .. }
            )
        {
            self.navigation = Some(overlay);
            return;
        }
        match overlay {
            Overlay::Commands {
                mut query,
                mut index,
            } => {
                let commands = self.commands(&query);
                if key.key == "enter" {
                    if let Some(command) = commands.get(index).cloned() {
                        self.run_command(command, window, cx);
                        return;
                    }
                } else {
                    edit_list(key, &mut query, &mut index, commands.len());
                }
                self.navigation = Some(Overlay::Commands { query, index });
            }
            Overlay::Agents { index } => {
                self.agent_mode_key(name, index, window, cx);
                return;
            }
            Overlay::Tabs {
                workspace_id,
                tab_id,
            } => {
                self.tab_mode_key(name, workspace_id, tab_id, window, cx);
            }
            Overlay::Panes(target) => {
                self.pane_mode_key(name, target, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub(super) fn leader_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.leader || text.is_empty() {
            return;
        }
        self.set_leader(false, cx);
        if let Some(command) = workspace_command_from_text(text) {
            self.run_command(Command::Workspace(command), window, cx);
        }
        cx.notify();
    }

    pub(super) fn navigation_text(
        &mut self,
        text: &str,
        committed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        if self.leader {
            shortcuts::cancel_ime_composition(window, cx);
            self.leader_text(text, window, cx);
            return;
        }
        let Some(overlay) = self.navigation.take() else {
            return;
        };
        match overlay {
            Overlay::Tabs {
                workspace_id,
                tab_id,
            } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.tab_mode_key(shortcuts::ime_key(text), workspace_id, tab_id, window, cx);
                cx.notify();
            }
            Overlay::Panes(target) => {
                shortcuts::cancel_ime_composition(window, cx);
                self.pane_mode_key(shortcuts::ime_key(text), target, window, cx);
            }
            Overlay::Agents { index } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.agent_mode_key(shortcuts::ime_key(text), index, window, cx);
            }
            Overlay::Commands {
                mut query,
                mut index,
            } => {
                if committed && query.len() + text.len() <= 256 {
                    query.push_str(text);
                    index = 0;
                }
                self.navigation = Some(Overlay::Commands { query, index });
                cx.notify();
            }
        }
    }

    fn agent_mode_key(
        &mut self,
        name: &str,
        mut index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = Provider::LAUNCHABLE.len();
        if count == 0 {
            cx.notify();
            return;
        }
        index = index.min(count - 1);
        let provider = Provider::LAUNCHABLE[index];
        match name {
            "up" | "k" => index = index.saturating_sub(1),
            "down" | "j" => index = (index + 1).min(count - 1),
            "enter" => {
                self.launch_agent(provider, Target::TabLabel(String::new()), window, cx);
                return;
            }
            "r" => {
                self.launch_agent(
                    provider,
                    Target::SplitAxis(SplitAxis::Horizontal as i32),
                    window,
                    cx,
                );
                return;
            }
            "d" => {
                self.launch_agent(
                    provider,
                    Target::SplitAxis(SplitAxis::Vertical as i32),
                    window,
                    cx,
                );
                return;
            }
            _ => {}
        }
        self.navigation = Some(Overlay::Agents { index });
        cx.notify();
    }

    pub(super) fn focus_pane_target(
        &mut self,
        target: ViewSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        self.select(target, false, window, cx);
    }

    pub(super) fn split_pane_target(
        &mut self,
        target: ViewSelection,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let axis = axis as i32;
        if self.selected.as_ref() == Some(&target) {
            self.create(Target::SplitAxis(axis));
        } else if self
            .session
            .as_ref()
            .is_some_and(|session| session.ui().split_target_supported)
        {
            self.create(Target::SplitPane(SplitPane {
                pane_id: target.pane_id,
                axis,
            }));
        } else {
            self.error = Some("Focus that pane before splitting on this daemon version.".into());
            cx.notify();
        }
    }

    pub(super) fn focus_tab(
        &mut self,
        workspace_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((selected, inventory)) = self.navigation_target() else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let Some(workspace) = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        }) else {
            self.dismiss_overlay(window, cx);
            return;
        };
        if let Some((target, open)) = workspace
            .tabs
            .iter()
            .find(|tab| tab.tab_id == tab_id)
            .and_then(|tab| self.choose(workspace, tab, &inventory))
        {
            self.dismiss_overlay(window, cx);
            self.open_pane(target, open, window, cx);
        }
    }

    pub(super) fn new_tab_from_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_overlay(window, cx);
        self.create(Target::TabLabel(String::new()));
    }

    pub(super) fn reorder_tab_step(
        &mut self,
        workspace_id: String,
        tab_id: String,
        step: TabStep,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = &self.session
            && let Some(view) = session.tab_reorder_view()
        {
            session.reorder_tab(
                &view,
                workspace_id.clone(),
                tab_id.clone(),
                Placement::Step(step as i32),
            );
        }
        self.navigation = Some(Overlay::Tabs {
            workspace_id,
            tab_id,
        });
        cx.notify();
    }

    fn pane_mode_key(
        &mut self,
        name: &str,
        mut target: ViewSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match name {
            "enter" => {
                self.focus_pane_target(target, window, cx);
                return;
            }
            "r" | "d" => {
                let axis = if name == "r" {
                    SplitAxis::Horizontal
                } else {
                    SplitAxis::Vertical
                };
                self.split_pane_target(target, axis, window, cx);
                return;
            }
            "x" => {
                if self.close_highlighted(
                    CloseView {
                        workspace_id: target.workspace_id.clone(),
                        tab_id: Some(target.tab_id.clone()),
                        pane_id: Some(target.pane_id.clone()),
                        ..Default::default()
                    },
                    window,
                    cx,
                ) {
                    return;
                }
            }
            key => {
                if let Some(next) =
                    pane_direction(key).and_then(|direction| self.neighbor(&target, direction))
                {
                    target = next;
                }
            }
        }
        self.navigation = Some(Overlay::Panes(target));
        cx.notify();
    }

    fn tab_mode_key(
        &mut self,
        key: &str,
        workspace_id: String,
        mut tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((selected, inventory)) = self.navigation_target() else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let Some(workspace) = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        }) else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let index = workspace.tabs.iter().position(|tab| tab.tab_id == tab_id);
        match key {
            "enter" => {
                self.focus_tab(&workspace_id, &tab_id, window, cx);
                return;
            }
            "n" => {
                self.new_tab_from_overlay(window, cx);
                return;
            }
            "x" if index.is_some() => {
                if self.close_highlighted(
                    CloseView {
                        workspace_id: workspace_id.clone(),
                        tab_id: Some(tab_id.clone()),
                        ..Default::default()
                    },
                    window,
                    cx,
                ) {
                    return;
                }
            }
            "[" | "]" if index.is_some() => {
                let step = if key == "[" {
                    TabStep::Left
                } else {
                    TabStep::Right
                };
                self.reorder_tab_step(workspace_id, tab_id, step, cx);
                return;
            }
            "h" | "left" | "up" | "l" | "right" | "down" => {
                if let Some(index) = index.or_else(|| {
                    workspace
                        .tabs
                        .iter()
                        .position(|tab| tab.tab_id == selected.tab_id)
                }) {
                    let next = if matches!(key, "h" | "left" | "up") {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(workspace.tabs.len() - 1)
                    };
                    tab_id = workspace.tabs[next].tab_id.clone();
                }
            }
            _ => {}
        }
        self.navigation = Some(Overlay::Tabs {
            workspace_id,
            tab_id,
        });
    }

    pub(super) fn close_highlighted(
        &mut self,
        mut target: CloseView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self.session.clone().filter(|session| {
            let ui = session.ui();
            ui.can_close()
                && ui.selected.as_ref().is_some_and(|active| {
                    active.workspace_id == target.workspace_id
                        && (target.pane_id.is_none()
                            || target.tab_id.as_ref() == Some(&active.tab_id))
                })
        }) else {
            return false;
        };
        target.expected_view_revision = Some(session.view_revision());
        self.dismiss_overlay(window, cx);
        session.close(target);
        true
    }

    fn neighbor(&self, view: &ViewSelection, direction: Direction) -> Option<ViewSelection> {
        let (_, inventory) = self.navigation_target()?;
        let tab = inventory
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == view.workspace_id)?
            .tabs
            .iter()
            .find(|tab| tab.tab_id == view.tab_id)?;
        let mut panes = Vec::new();
        pane_rects(tab, 0, Rect::UNIT, &mut panes);
        let index = Rect::neighbor(&panes, &view.pane_id.as_str(), direction)?;
        Some(ViewSelection {
            pane_id: panes[index].0.into(),
            ..view.clone()
        })
    }
}

pub(super) fn collect_panes(tab: &TabState) -> Vec<PaneEntry> {
    fn visit(tab: &TabState, index: usize, panes: &mut Vec<PaneEntry>) {
        let Some(node) = tab.nodes.get(index) else {
            return;
        };
        match &node.body {
            Some(Node::PaneId(pane_id)) => {
                let ordinal = panes.len() + 1;
                panes.push(PaneEntry {
                    ordinal,
                    pane_id: pane_id.clone(),
                    title: node.title.clone(),
                });
            }
            Some(Node::Split(split)) => {
                for &child in &split.children {
                    visit(tab, child as usize, panes);
                }
            }
            None => {}
        }
    }
    let mut panes = Vec::new();
    visit(tab, 0, &mut panes);
    panes
}

fn matching<T>(
    items: impl IntoIterator<Item = T>,
    query: &str,
    label: impl Fn(&T) -> &str,
) -> Vec<T> {
    let query = query.to_lowercase();
    items
        .into_iter()
        .filter(|item| label(item).to_lowercase().contains(&query))
        .collect()
}

fn workspace_command_from_text(text: &str) -> Option<WorkspaceCommand> {
    let [suffix] = shortcuts::ime_key(text).as_bytes() else {
        return None;
    };
    WorkspaceCommand::from_key(char::from(*suffix))
}

fn workspace_command(key: &gpui::Keystroke) -> Option<WorkspaceCommand> {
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

fn edit_list(key: &gpui::Keystroke, query: &mut String, index: &mut usize, len: usize) {
    match key.key.as_str() {
        "up" => *index = index.saturating_sub(1),
        "down" => *index = (*index + 1).min(len.saturating_sub(1)),
        "backspace" => {
            query.pop();
            *index = 0;
        }
        _ => {
            if let Some(text) = key_text(key).filter(|text| query.len() + text.len() <= 256) {
                query.push_str(text);
                *index = 0;
            }
        }
    }
}

fn direction(key: &str) -> Option<Direction> {
    Some(match key {
        "left" => Direction::Left,
        "right" => Direction::Right,
        "up" => Direction::Up,
        "down" => Direction::Down,
        _ => return None,
    })
}

fn pane_direction(key: &str) -> Option<Direction> {
    match key {
        "h" => Some(Direction::Left),
        "j" => Some(Direction::Down),
        "k" => Some(Direction::Up),
        "l" => Some(Direction::Right),
        _ => direction(key),
    }
}

fn wire_provider(provider: Provider) -> Option<AgentProvider> {
    match provider {
        Provider::Claude => Some(AgentProvider::Claude),
        Provider::Codex => Some(AgentProvider::Codex),
        Provider::Antigravity => Some(AgentProvider::Antigravity),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

fn pane_rects<'a>(tab: &'a TabState, index: usize, region: Rect, panes: &mut Vec<(&'a str, Rect)>) {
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
    use super::*;
    use gpui::Keystroke;

    #[test]
    fn leader_commands_match_korean_key_positions() {
        for (stroke, command) in [
            ("w->ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("p->ᅦ", WorkspaceCommand::Panes),
            ("a", WorkspaceCommand::LaunchAgent),
            ("ㅁ", WorkspaceCommand::LaunchAgent),
            ("ㅇ", WorkspaceCommand::Detach),
            ("shift-/->?", WorkspaceCommand::Commands),
        ] {
            assert_eq!(
                workspace_command(&Keystroke::parse(stroke).unwrap()),
                Some(command)
            );
        }
        for stroke in ["k->ㅏ", "c->ㅊ", "shift-t->ㅆ", "ctrl-ㅅ", "t->한글"] {
            assert_eq!(workspace_command(&Keystroke::parse(stroke).unwrap()), None);
        }
    }

    #[test]
    fn leader_text_maps_korean_ime_jamo_to_commands() {
        for (text, command) in [
            ("ㅈ", WorkspaceCommand::Workspaces),
            ("ㅅ", WorkspaceCommand::Tabs),
            ("ㅔ", WorkspaceCommand::Panes),
            ("ㅁ", WorkspaceCommand::LaunchAgent),
            ("ㅇ", WorkspaceCommand::Detach),
            (".", WorkspaceCommand::RenameTab),
            ("?", WorkspaceCommand::Commands),
            ("[", WorkspaceCommand::PreviousTab),
            ("]", WorkspaceCommand::NextTab),
        ] {
            assert_eq!(workspace_command_from_text(text), Some(command));
        }
        for text in ["ㅆ", "ㄱ", "ㅏ", "ㅊ", "한글", ""] {
            assert_eq!(workspace_command_from_text(text), None);
        }
    }

    #[test]
    fn command_search_keeps_korean_text() {
        let mut query = String::new();
        let mut index = 0;
        for stroke in ["t->ㅅ", "g->한글"] {
            edit_list(
                &Keystroke::parse(stroke).unwrap(),
                &mut query,
                &mut index,
                1,
            );
        }
        assert_eq!(query, "ㅅ한글");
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
    fn command_shortcut_formats_workspace_commands_only() {
        assert_eq!(
            Command::Workspace(WorkspaceCommand::Tabs).shortcut(),
            Some("Ctrl+] t".into())
        );
        assert_eq!(
            Command::Workspace(WorkspaceCommand::LaunchAgent).shortcut(),
            Some("Ctrl+] a".into())
        );
        assert_eq!(Command::NewWorkspace.shortcut(), None);
        assert_eq!(Command::Zoom.shortcut(), None);
    }
}
