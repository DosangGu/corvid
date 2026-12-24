use corvid_core::layout::{Axis, CloseTarget};
use corvid_core::shortcuts::dubeolsik_key;
use uuid::Uuid;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Keymap {
    pub(crate) workspace_ui: bool,
    pub(crate) naming: bool,
    pub(crate) tabs: bool,
    pub(crate) panes: bool,
    pub(crate) close: bool,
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
    BeginRename(Option<Uuid>),
    RenameTab {
        tab: Option<Uuid>,
        name: String,
    },
    Detach,
    Tab(TabCommand),
    RequestRestartPane,
    ConfirmRestartPane,
    Browse(super::navigation::Kind),
    InvokePlugin {
        plugin_id: String,
        action_id: String,
        title: String,
    },
    PreviousCommand,
    CopyLastOutput,
    End(CloseTarget),
    Click(Uuid, super::navigation::Mouse),
    DisconnectOthers,
}

impl Keymap {
    pub(in crate::terminal) fn command(self, bytes: &[u8]) -> Option<KeyCommand> {
        let bytes = shortcut_keys(bytes);
        if self.workspace_ui {
            use super::navigation::Kind;
            use corvid_core::navigation::WorkspaceCommand as Cmd;
            if let [key] = bytes
                && let Some(command) = Cmd::from_key(char::from(*key))
            {
                return match command {
                    Cmd::Workspaces => Some(KeyCommand::Browse(Kind::Workspaces)),
                    Cmd::Tabs if self.tabs => Some(KeyCommand::Browse(Kind::Tabs)),
                    Cmd::Panes if self.panes => Some(KeyCommand::Browse(Kind::Panes)),
                    Cmd::Detach => Some(KeyCommand::Detach),
                    _ => None,
                };
            }
        }
        match bytes {
            b"." if self.naming && !self.workspace_ui => Some(KeyCommand::BeginRename(None)),
            b"d" => Some(KeyCommand::Detach),
            b"n" if self.tabs => Some(KeyCommand::Tab(TabCommand::Next)),
            b"p" if self.tabs => Some(KeyCommand::Tab(TabCommand::Previous)),
            b"t" if self.tabs => Some(KeyCommand::Tab(TabCommand::Create)),
            b"%" if self.panes => Some(KeyCommand::Tab(TabCommand::Split(Axis::Horizontal))),
            b"\"" if self.panes => Some(KeyCommand::Tab(TabCommand::Split(Axis::Vertical))),
            b"o" if self.panes => Some(KeyCommand::Tab(TabCommand::NextPane)),
            b"R" if self.close => Some(KeyCommand::RequestRestartPane),
            [digit @ b'1'..=b'9'] if self.tabs => Some(KeyCommand::Tab(TabCommand::Index(
                usize::from(digit - b'1'),
            ))),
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

/// Defensively normalize Kitty CSI-u sequences for daemon-side overlays
/// (and drop key-release events) so overlays stay responsive even if an outer
/// terminal emits extended key sequences while an inner app enabled Kitty mode.
pub(in crate::terminal) fn normalize_overlay_key(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    use std::borrow::Cow;

    if let Some(body) = bytes.strip_prefix(b"\x1b[")
        && let Some((&final_byte, params)) = body.split_last()
        && matches!(
            final_byte,
            b'u' | b'~' | b'A' | b'B' | b'C' | b'D' | b'H' | b'F'
        )
        && let Ok(text) = std::str::from_utf8(params)
        && text
            .split(';')
            .nth(1)
            .and_then(|mod_field| mod_field.split(':').nth(1))
            == Some("3")
    {
        return Cow::Borrowed(b"");
    }

    match bytes {
        b"\x1b[27u" | b"\x1b[27;1u" => Cow::Borrowed(b"\x1b"),
        b"\x1b[13u" | b"\x1b[13;1u" => Cow::Borrowed(b"\r"),
        b"\x1b[9u" | b"\x1b[9;1u" => Cow::Borrowed(b"\t"),
        b"\x1b[127u" | b"\x1b[127;1u" => Cow::Borrowed(b"\x7f"),
        b"\x1b[127;3u" => Cow::Borrowed(b"\x1b\x7f"),
        b"\x1b[99;5u" => Cow::Borrowed(b"\x03"),
        b"\x1b[112;5u" => Cow::Borrowed(b"\x10"),
        b"\x1b[110;5u" => Cow::Borrowed(b"\x0e"),
        b"\x1b[117;5u" => Cow::Borrowed(b"\x15"),
        b"\x1b[119;5u" => Cow::Borrowed(b"\x17"),
        b"\x1b[93;5u" => Cow::Borrowed(&[corvid_core::KEY_LEADER]),
        b"\x1b[1;1A" => Cow::Borrowed(b"\x1b[A"),
        b"\x1b[1;1B" => Cow::Borrowed(b"\x1b[B"),
        b"\x1b[1;1C" => Cow::Borrowed(b"\x1b[C"),
        b"\x1b[1;1D" => Cow::Borrowed(b"\x1b[D"),
        b"\x1b[1;1H" => Cow::Borrowed(b"\x1b[H"),
        b"\x1b[1;1F" => Cow::Borrowed(b"\x1b[F"),
        _ => Cow::Borrowed(bytes),
    }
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
