use corvid_core::layout::{Axis, CloseTarget, Location};
use corvid_core::shortcuts::dubeolsik_key;
use uuid::Uuid;

use crate::plugins::LeaderCommand;

#[derive(Clone, Copy, Default)]
pub(crate) struct Keymap {
    pub(crate) workspace_ui: bool,
    pub(crate) naming: bool,
    pub(crate) tabs: bool,
    pub(crate) pairing: bool,
    pub(crate) panes: bool,
    pub(crate) close: bool,
    pub(crate) pane_writer: bool,
    pub(crate) disconnect: bool,
    pub(crate) clipboard_write: bool,
    pub(crate) terminal_notifications: bool,
    pub(crate) command_history: bool,
    pub(crate) kitty_graphics: bool,
    pub(crate) kitty_dnd: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputMode {
    Passthrough,
    Command,
}

#[derive(Clone)]
pub(crate) enum TabCommand {
    Next,
    Previous,
    Create,
    Launch {
        launch: crate::terminal::Launch,
        axis: Option<Axis>,
    },
    Split(Axis),
    NextPane,
    Pane(Uuid),
    Workspace(Uuid),
    SplitAt(Uuid, Axis),
    Index(usize),
    Select(Uuid),
}

pub(in crate::terminal) enum KeyCommand {
    BeginRename,
    RenameTab(String),
    Detach,
    Tab(TabCommand),
    Close(CloseKind),
    RequestRestartPane,
    ConfirmRestartPane,
    PickTab,
    Browse(super::navigation::Kind),
    InvokeLeaderPlugin {
        plugin_id: String,
        action_id: String,
    },
    PreviousCommand,
    CopyLastOutput,
    End(CloseTarget),
    Click(Uuid, super::navigation::Mouse),
    PairController,
    DisconnectOthers,
}

pub(in crate::terminal) enum CloseKind {
    Pane,
    Tab,
    Workspace,
}

impl CloseKind {
    pub(in crate::terminal) fn target(self, location: Location) -> CloseTarget {
        match self {
            Self::Pane => CloseTarget::Pane(location),
            Self::Tab => CloseTarget::Tab {
                workspace: location.workspace,
                tab: location.tab,
            },
            Self::Workspace => CloseTarget::Workspace(location.workspace),
        }
    }
}

impl Keymap {
    pub(in crate::terminal) fn command(self, bytes: &[u8]) -> Option<KeyCommand> {
        self.command_with_plugins(bytes, &[])
    }

    pub(in crate::terminal) fn command_with_plugins(
        self,
        bytes: &[u8],
        plugin_commands: &[LeaderCommand],
    ) -> Option<KeyCommand> {
        let bytes = shortcut_keys(bytes);
        if self.workspace_ui {
            use super::navigation::Kind;
            use corvid_core::navigation::WorkspaceCommand as Cmd;
            if let [key] = bytes {
                if let Some(command) = Cmd::from_key(char::from(*key)) {
                    return match command {
                        Cmd::Workspaces => Some(KeyCommand::Browse(Kind::Workspaces)),
                        Cmd::Tabs if self.tabs => Some(KeyCommand::Browse(Kind::Tabs)),
                        Cmd::Panes if self.panes => Some(KeyCommand::Browse(Kind::Panes)),
                        Cmd::PreviousTab if self.tabs => {
                            Some(KeyCommand::Tab(TabCommand::Previous))
                        }
                        Cmd::NextTab if self.tabs => Some(KeyCommand::Tab(TabCommand::Next)),
                        Cmd::RenameTab if self.naming => Some(KeyCommand::BeginRename),
                        Cmd::Detach => Some(KeyCommand::Detach),
                        _ => None,
                    };
                }
                if self.tabs
                    && let Some(plugin) = plugin_commands
                        .iter()
                        .find(|cmd| cmd.leader_key == char::from(*key))
                {
                    return Some(KeyCommand::InvokeLeaderPlugin {
                        plugin_id: plugin.plugin_id.clone(),
                        action_id: plugin.action_id.clone(),
                    });
                }
            }
            // Workspace navigation handles closure through the visible selectors.
            if matches!(bytes, b"X" | b"T" | b"S") {
                return None;
            }
        }
        match bytes {
            b"." if self.naming => Some(KeyCommand::BeginRename),
            b"d" => Some(KeyCommand::Detach),
            b"n" if self.tabs => Some(KeyCommand::Tab(TabCommand::Next)),
            b"p" if self.tabs => Some(KeyCommand::Tab(TabCommand::Previous)),
            b"t" if self.tabs => Some(KeyCommand::Tab(TabCommand::Create)),
            b"%" if self.panes => Some(KeyCommand::Tab(TabCommand::Split(Axis::Horizontal))),
            b"\"" if self.panes => Some(KeyCommand::Tab(TabCommand::Split(Axis::Vertical))),
            b"o" if self.panes => Some(KeyCommand::Tab(TabCommand::NextPane)),
            b"X" if self.close => Some(KeyCommand::Close(CloseKind::Pane)),
            b"R" if self.close => Some(KeyCommand::RequestRestartPane),
            b"T" if self.close => Some(KeyCommand::Close(CloseKind::Tab)),
            b"S" if self.close => Some(KeyCommand::Close(CloseKind::Workspace)),
            [digit @ b'1'..=b'9'] if self.tabs => Some(KeyCommand::Tab(TabCommand::Index(
                usize::from(digit - b'1'),
            ))),
            b"w" if self.tabs => Some(KeyCommand::PickTab),
            b"r" if self.pairing => Some(KeyCommand::PairController),
            b"D" if self.disconnect => Some(KeyCommand::DisconnectOthers),
            _ => None,
        }
    }
}

pub(in crate::terminal) fn shortcut_keys(bytes: &[u8]) -> &[u8] {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(dubeolsik_key)
        .map_or(bytes, str::as_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_pane_key_requires_close_capability() {
        let mut keymap = Keymap::default();
        assert!(keymap.command(b"R").is_none());
        keymap.close = true;
        assert!(matches!(
            keymap.command(b"R"),
            Some(KeyCommand::RequestRestartPane)
        ));
        keymap.workspace_ui = true;
        assert!(matches!(
            keymap.command(b"R"),
            Some(KeyCommand::RequestRestartPane)
        ));
    }
}
