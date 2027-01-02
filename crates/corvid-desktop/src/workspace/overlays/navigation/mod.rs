mod actions;
mod palette;
mod popover;

pub(in crate::workspace) use actions::NavigationInput;

use std::cell::Cell;

use super::super::*;
use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};
use corvid_core::navigation::WorkspaceCommand;
use corvid_extension_host::{PluginLaunchTarget, PluginPaneLaunchState, PluginPermission};
use gpui::{ScrollHandle, Subscription};

pub(in crate::workspace) enum Overlay {
    Commands {
        input: Entity<TextInput>,
        query: String,
        index: usize,
        scroll: ScrollHandle,
        _sub: Subscription,
    },
    Tabs {
        workspace_id: String,
        tab_id: String,
        scroll: ScrollHandle,
        revealed_index: Cell<Option<usize>>,
    },
    Panes {
        target: ViewSelection,
        scroll: ScrollHandle,
        revealed_index: Cell<Option<usize>>,
    },
}

impl Overlay {
    pub(in crate::workspace) fn highlighted_tab(&self, workspace: &str) -> Option<&str> {
        match self {
            Self::Tabs {
                workspace_id,
                tab_id,
                ..
            } if workspace_id == workspace => Some(tab_id),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workspace) enum CommandSource {
    Palette,
    Direct,
}

#[derive(Clone)]
pub(in crate::workspace) enum Command {
    Workspace(WorkspaceCommand),
    PreviousTab,
    NextTab,
    RenameTab,
    NewWorkspace,
    NewWindow,
    CloseWindow,
    Quit,
    Settings,
    Plugins,
    InstallStreamDeckPlugin,
    McpSetup {
        agent: &'static str,
        title: &'static str,
        connect: bool,
    },
    Plugin {
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        title: String,
    },
    Reconnect,
    OpenTerminal,
    History(bool),
    PreviousPrompt,
    CopyLastOutput,
    Zoom,
    FlipSplitOrientation,
    SwapPanes,
}

impl Command {
    pub(in crate::workspace) fn category(&self) -> &str {
        match self {
            Self::Workspace(WorkspaceCommand::Workspaces | WorkspaceCommand::Detach)
            | Self::NewWorkspace
            | Self::Reconnect
            | Self::OpenTerminal => "Workspace",
            Self::Workspace(WorkspaceCommand::Tabs)
            | Self::PreviousTab
            | Self::NextTab
            | Self::RenameTab => "Tab",
            Self::Workspace(WorkspaceCommand::Panes)
            | Self::Zoom
            | Self::FlipSplitOrientation
            | Self::SwapPanes => "Pane",
            Self::Workspace(WorkspaceCommand::Commands)
            | Self::NewWindow
            | Self::CloseWindow
            | Self::Quit
            | Self::Settings
            | Self::Plugins
            | Self::InstallStreamDeckPlugin => "App",
            Self::McpSetup { .. } => "MCP",
            Self::Plugin { plugin_name, .. } => plugin_name.as_str(),
            Self::History(_) | Self::PreviousPrompt | Self::CopyLastOutput => "Terminal",
        }
    }

    pub(in crate::workspace) fn label(&self) -> &str {
        match self {
            Self::Workspace(action) => action.label(),
            Self::PreviousTab => "Previous tab",
            Self::NextTab => "Next tab",
            Self::RenameTab => "Rename tab",
            Self::NewWorkspace => "New workspace",
            Self::NewWindow => "New window",
            Self::CloseWindow => "Close window",
            Self::Quit => "Quit Corvid Desktop",
            Self::Settings => "Settings",
            Self::Plugins => "Plugins",
            Self::InstallStreamDeckPlugin => "Install Stream Deck plugin",
            Self::McpSetup { title, .. } => title,
            Self::Plugin { title, .. } => title.as_str(),
            Self::Reconnect => "Reconnect",
            Self::OpenTerminal => "Open terminal",
            Self::History(false) => "Browse terminal history",
            Self::History(true) => "Search terminal history",
            Self::PreviousPrompt => "Previous command",
            Self::CopyLastOutput => "Copy last command output",
            Self::Zoom => "Expand or restore active pane",
            Self::FlipSplitOrientation => "Flip split orientation",
            Self::SwapPanes => "Swap panes",
        }
    }

    pub(in crate::workspace) fn palette_id(&self) -> String {
        match self {
            Self::Workspace(action) => format!("core:{}", action.key()),
            Self::PreviousTab => "core:previous-tab".into(),
            Self::NextTab => "core:next-tab".into(),
            Self::RenameTab => "core:rename-tab".into(),
            Self::NewWorkspace => "core:new-workspace".into(),
            Self::NewWindow => "core:new-window".into(),
            Self::CloseWindow => "core:close-window".into(),
            Self::Quit => "core:quit".into(),
            Self::Settings => "core:settings".into(),
            Self::Plugins => "core:plugins".into(),
            Self::InstallStreamDeckPlugin => "core:install-stream-deck-plugin".into(),
            Self::McpSetup { agent, connect, .. } => {
                let verb = if *connect { "connect" } else { "disconnect" };
                format!("mcp:{verb}:{agent}")
            }
            Self::Plugin {
                plugin_id,
                action_id,
                ..
            } => format!("plugin:{plugin_id}:{action_id}"),
            Self::Reconnect => "core:reconnect".into(),
            Self::OpenTerminal => "core:open-terminal".into(),
            Self::History(false) => "core:history-browse".into(),
            Self::History(true) => "core:history-search".into(),
            Self::PreviousPrompt => "core:previous-prompt".into(),
            Self::CopyLastOutput => "core:copy-last-output".into(),
            Self::Zoom => "core:zoom".into(),
            Self::FlipSplitOrientation => "core:flip-split-orientation".into(),
            Self::SwapPanes => "core:swap-panes".into(),
        }
    }

    pub(in crate::workspace) fn history_id(&self, source: CommandSource) -> Option<String> {
        (source == CommandSource::Palette
            && !matches!(self, Self::Workspace(WorkspaceCommand::Commands)))
        .then(|| self.palette_id())
    }

    pub(in crate::workspace) fn shortcut(&self) -> Option<String> {
        match self {
            Self::Workspace(command) => Some(format!("Ctrl+] {}", command.key())),
            Self::RenameTab => Some("Ctrl+] t r".into()),
            _ => None,
        }
    }
}

pub(in crate::workspace) struct PaneEntry {
    pub(in crate::workspace) ordinal: usize,
    pub(in crate::workspace) pane_id: String,
    pub(in crate::workspace) title: String,
}

impl WorkspaceView {
    pub(in crate::workspace) fn navigation_target(
        &self,
    ) -> Option<(ViewSelection, Arc<Inventory>)> {
        navigation_target_from_ui(self.session.as_ref()?.ui())
    }

    pub(in crate::workspace) fn pane_highlight(&self, id: &str) -> bool {
        matches!(&self.navigation, Some(Overlay::Panes { target, .. }) if target.pane_id == id)
    }

    pub(in crate::workspace) fn show_commands(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_command(
            Command::Workspace(WorkspaceCommand::Commands),
            CommandSource::Direct,
            window,
            cx,
        );
    }

    pub(in crate::workspace) fn toggle_commands(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(in crate::workspace) fn open_commands_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_overlays(cx);
        let input = cx.new(|cx| {
            let input = TextInput::new(
                TextInputOptions {
                    placeholder: "Search commands…".into(),
                    max_bytes: 256,
                    filter: InputFilter::NoControl,
                    ..Default::default()
                },
                window,
                cx,
            );
            input.focus(window, cx);
            input
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |view, input, event, window, cx| match event {
                TextInputEvent::Changed { .. } => {
                    let next_query = input.read(cx).text().to_owned();
                    if let Some(Overlay::Commands {
                        query,
                        index,
                        scroll,
                        ..
                    }) = &mut view.navigation
                    {
                        *query = next_query;
                        *index = 0;
                        scroll.scroll_to_top_of_item(0);
                        cx.notify();
                    }
                }
                TextInputEvent::Submit => view.run_selected_command(window, cx),
                TextInputEvent::Cleared | TextInputEvent::Focus => {}
            },
        );
        self.navigation = Some(Overlay::Commands {
            input,
            query: String::new(),
            index: 0,
            scroll: ScrollHandle::new(),
            _sub: sub,
        });
        cx.notify();
    }

    pub(in crate::workspace) fn rename_tab_from_overlay(
        &mut self,
        workspace_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((selected, _)) = self.navigation_target() else {
            self.dismiss_overlay(window, cx);
            return;
        };
        if selected.workspace_id == workspace_id && selected.tab_id == tab_id {
            self.open_naming(window, cx);
        } else {
            self.focus_tab(workspace_id, tab_id, window, cx);
            self.pending_rename_tab = Some((workspace_id.to_owned(), tab_id.to_owned()));
        }
    }

    pub(crate) fn matches_plugin_target(
        &self,
        host_id: Option<&str>,
        workspace_id: Option<&str>,
    ) -> bool {
        let Some(ui) = self.session.as_ref().map(|session| session.ui()) else {
            return false;
        };
        if let Some(expected_host) = host_id
            && ui.host_id.as_deref() != Some(expected_host)
        {
            return false;
        }
        if let Some(expected_workspace) = workspace_id
            && ui.selected.as_ref().map(|sel| sel.workspace_id.as_str()) != Some(expected_workspace)
        {
            return false;
        }
        true
    }

    pub(crate) fn launch_plugin_pane(
        &mut self,
        request: PluginPaneLaunchState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.navigation_target().is_none() {
            return;
        }
        if !self
            .windows
            .plugin_snapshot()
            .registry
            .has_permission(&request.plugin_id, PluginPermission::ActionLaunchPane)
        {
            self.set_error(
                format!(
                    "Plugin '{}' lacks action.launch_pane permission.",
                    request.plugin_id
                ),
                cx,
            );
            return;
        }
        if !corvid_protocol::valid_launcher_argv(&request.argv) {
            self.set_error(
                format!(
                    "Plugin '{}' provided an invalid launch command.",
                    request.plugin_id
                ),
                cx,
            );
            return;
        }
        let (target, split_before) = match request.target {
            PluginLaunchTarget::NewTab => (Target::TabLabel(String::new()), false),
            PluginLaunchTarget::SplitHorizontal => {
                (Target::SplitAxis(SplitAxis::Horizontal as i32), false)
            }
            PluginLaunchTarget::SplitVertical => {
                (Target::SplitAxis(SplitAxis::Vertical as i32), false)
            }
            PluginLaunchTarget::SplitHorizontalBefore => {
                (Target::SplitAxis(SplitAxis::Horizontal as i32), true)
            }
            PluginLaunchTarget::SplitVerticalBefore => {
                (Target::SplitAxis(SplitAxis::Vertical as i32), true)
            }
        };
        self.clear_error();
        self.dismiss_overlay(window, cx);
        self.create_with_launch(target, request.argv, split_before);
    }

    pub(in crate::workspace) fn set_leader(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.leader == active {
            return;
        }
        self.leader = active;
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |view, cx| view.set_leader_active(active, cx));
        }
        if let Some(selected) = &self.selected
            && let Some(plugin_pane) = self.plugin_panes.get(&selected.pane_id)
        {
            plugin_pane.update(cx, |view, cx| view.set_leader_active(active, cx));
        }
    }
}

pub(in crate::workspace) fn collect_panes(tab: &TabState) -> Vec<PaneEntry> {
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

/// Opening and stepping through leader/overlay navigation is a read-only local UI
/// projection; do not block it on `ui.changing` or background viewport resizes
/// after consuming the leader prefix.
fn navigation_target_from_ui(ui: Ui) -> Option<(ViewSelection, Arc<Inventory>)> {
    if !ui.can_write() {
        return None;
    }
    Some((ui.selected?, ui.inventory?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::WorkspaceState;

    fn sample_ui() -> Ui {
        let selection = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };
        Ui {
            restore_supported: false,
            recovery_supported: false,
            restore_results: Vec::new(),
            restore_unavailable: false,
            create_view_launch_supported: false,
            plugin_panes_supported: false,
            host_id: None,
            epoch: None,
            endpoint: None,
            terminal_id: None,
            selected: Some(selection),
            inventory: Some(Arc::new(Inventory {
                workspaces: vec![WorkspaceState {
                    workspace_id: "w1".into(),
                    label: "Local".into(),
                    tabs: Vec::new(),
                }],
                terminals: Vec::new(),
                clients: Vec::new(),
                hub_snapshot: None,
            })),
            inventory_ready: true,
            message: String::new(),
            connected: true,
            changing: false,
            restart_supported: false,
            session_clients_supported: false,
            closed_view: false,
            reconnecting: false,
            ssh_offline: false,
            reconnect_target: None,
            inventory_offline: false,
            remote_host: None,
            daemon_upgrade_available: None,
            direct_mode: false,
        }
    }

    #[test]
    fn navigation_target_stays_available_while_view_change_is_in_flight() {
        let mut ui = sample_ui();
        ui.changing = true;

        let target = navigation_target_from_ui(ui);
        assert!(target.is_some());
        assert_eq!(target.unwrap().0.pane_id, "p1");
    }

    #[test]
    fn navigation_target_requires_writable_connected_session_with_selection() {
        let mut disconnected = sample_ui();
        disconnected.connected = false;
        assert!(navigation_target_from_ui(disconnected).is_none());

        let mut no_selection = sample_ui();
        no_selection.selected = None;
        assert!(navigation_target_from_ui(no_selection).is_none());

        let mut no_inventory = sample_ui();
        no_inventory.inventory = None;
        assert!(navigation_target_from_ui(no_inventory).is_none());
    }
}
