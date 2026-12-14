mod actions;
mod palette;
mod popover;

use super::super::*;
use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};
use corvid_core::navigation::WorkspaceCommand;
use corvid_extension_host::{PluginLauncherItemState, PluginLauncherState, PluginPermission};
use gpui::Subscription;

pub(in crate::workspace) enum Overlay {
    Commands {
        input: Entity<TextInput>,
        query: String,
        index: usize,
        _sub: Subscription,
    },
    PluginLauncher {
        plugin_id: String,
        title: String,
        subtitle: Option<String>,
        leader_key: Option<String>,
        items: Vec<PluginLauncherItemState>,
        index: usize,
    },
    Tabs {
        workspace_id: String,
        tab_id: String,
    },
    Panes(ViewSelection),
}

impl Overlay {
    pub(in crate::workspace) fn highlighted_tab(&self, workspace: &str) -> Option<&str> {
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
pub(in crate::workspace) enum Command {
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
        leader_key: Option<String>,
    },
    Reconnect,
    OpenTerminal,
    History(bool),
    PreviousPrompt,
    CopyLastOutput,
    Zoom,
}

#[derive(Clone)]
pub(in crate::workspace) enum LeaderEntry {
    Core(WorkspaceCommand),
    Plugin {
        plugin_id: String,
        action_id: String,
        title: String,
        key: String,
    },
}

impl Command {
    pub(in crate::workspace) fn label(&self) -> &str {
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

    pub(in crate::workspace) fn shortcut(&self) -> Option<String> {
        match self {
            Self::Workspace(command) => Some(format!("Ctrl+] {}", command.key())),
            Self::Plugin {
                leader_key: Some(key),
                ..
            } => Some(format!("Ctrl+] {key}")),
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
        let ui = self.session.as_ref()?.ui();
        if !ui.can_write() || ui.changing {
            return None;
        }
        Some((ui.selected?, ui.inventory?))
    }

    pub(in crate::workspace) fn pane_highlight(&self, id: &str) -> bool {
        matches!(&self.navigation, Some(Overlay::Panes(target)) if target.pane_id == id)
    }

    pub(in crate::workspace) fn show_commands(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_command(Command::Workspace(WorkspaceCommand::Commands), window, cx);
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
                    if let Some(Overlay::Commands { query, index, .. }) = &mut view.navigation {
                        *query = next_query;
                        *index = 0;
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
            _sub: sub,
        });
        cx.notify();
    }

    pub(crate) fn open_plugin_launcher(
        &mut self,
        launcher: PluginLauncherState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.navigation_target().is_none() {
            return;
        }
        if !self
            .extensions
            .has_permission(&launcher.plugin_id, PluginPermission::ActionLaunchPane)
        {
            self.set_error(
                format!(
                    "Plugin '{}' lacks action.launch_pane permission.",
                    launcher.plugin_id
                ),
                cx,
            );
            return;
        }
        if launcher.items.is_empty() {
            self.set_error(format!("{} has no launchable items.", launcher.title), cx);
            return;
        }
        self.show_navigation(
            Overlay::PluginLauncher {
                plugin_id: launcher.plugin_id,
                title: launcher.title,
                subtitle: launcher.subtitle,
                leader_key: launcher.leader_key,
                items: launcher.items,
                index: 0,
            },
            window,
            cx,
        );
    }

    pub(in crate::workspace) fn set_leader(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.leader == active {
            return;
        }
        self.leader = active;
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |view, cx| view.set_leader_active(active, cx));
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
