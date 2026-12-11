use std::time::Instant;

use corvid_core::Viewport;
use corvid_protocol::wire::AgentProvider;
use corvid_protocol::{CLIPBOARD_WRITE_CAPABILITY, RESPONSE_NOTIFICATION_CAPABILITY, Session};

use uuid::Uuid;

#[derive(Default)]
pub(super) struct TuiTerminalModes {
    pub(super) kitty_keyboard_supported: bool,
    pub(super) kitty_keyboard_flags: u32,
    pub(super) focus_events: bool,
    pub(super) pointer_shape: Option<corvid_protocol::wire::PointerShape>,
}

impl TuiTerminalModes {
    pub(super) fn new(kitty_keyboard_supported: bool) -> Self {
        Self {
            kitty_keyboard_supported,
            ..Self::default()
        }
    }

    pub(super) fn sync(&mut self, header: &corvid_protocol::wire::RenderHeader) -> Vec<u8> {
        let mut out = Vec::new();
        if self.kitty_keyboard_supported {
            let flags = header.kitty_keyboard_flags.unwrap_or(0);
            if flags != self.kitty_keyboard_flags {
                self.kitty_keyboard_flags = flags;
                let _ = std::io::Write::write_fmt(&mut out, format_args!("\x1b[={flags};1u"));
            }
        }
        let focus = header.focus_events.unwrap_or(false);
        if focus != self.focus_events {
            self.focus_events = focus;
            out.extend_from_slice(if focus {
                b"\x1b[?1004h"
            } else {
                b"\x1b[?1004l"
            });
        }
        let shape = header
            .pointer_shape
            .map(|_| header.pointer_shape())
            .filter(|s| *s != corvid_protocol::wire::PointerShape::Unspecified);
        if shape != self.pointer_shape {
            self.pointer_shape = shape;
            if let Some(name) = shape.and_then(pointer_shape_css_name) {
                let _ = std::io::Write::write_fmt(&mut out, format_args!("\x1b]22;{name}\x1b\\"));
            } else {
                out.extend_from_slice(b"\x1b]22;\x1b\\");
            }
        }
        out
    }

    pub(super) fn clear(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.kitty_keyboard_flags != 0 {
            self.kitty_keyboard_flags = 0;
            out.extend_from_slice(b"\x1b[=0;1u");
        }
        if self.focus_events {
            self.focus_events = false;
            out.extend_from_slice(b"\x1b[?1004l");
        }
        if self.pointer_shape.take().is_some() {
            out.extend_from_slice(b"\x1b]22;\x1b\\");
        }
        out
    }
}

pub(super) fn pointer_shape_css_name(
    shape: corvid_protocol::wire::PointerShape,
) -> Option<&'static str> {
    use corvid_protocol::wire::PointerShape;
    match shape {
        PointerShape::Unspecified => None,
        PointerShape::Default => Some("default"),
        PointerShape::Text => Some("text"),
        PointerShape::Pointer => Some("pointer"),
        PointerShape::Move => Some("move"),
        PointerShape::Grab => Some("grab"),
        PointerShape::Grabbing => Some("grabbing"),
        PointerShape::EwResize => Some("ew-resize"),
        PointerShape::NsResize => Some("ns-resize"),
        PointerShape::NotAllowed => Some("not-allowed"),
        PointerShape::Wait => Some("wait"),
        PointerShape::Crosshair => Some("crosshair"),
    }
}

pub(super) fn clipboard_write_enabled(session: &Session) -> bool {
    std::env::var_os("CORVID_ALLOW_CLIPBOARD_WRITE").is_none_or(|value| value != "0")
        && session
            .capabilities
            .iter()
            .any(|cap| cap == CLIPBOARD_WRITE_CAPABILITY)
}

#[derive(Clone, Copy)]
pub(super) enum ResponseNotification {
    Bell,
    Osc9,
}

impl ResponseNotification {
    pub(super) fn negotiate(session: &Session) -> Option<Self> {
        if !session
            .capabilities
            .iter()
            .any(|name| name == RESPONSE_NOTIFICATION_CAPABILITY)
        {
            return None;
        }
        match std::env::var("CORVID_NOTIFY").as_deref() {
            Ok("osc9") => Some(Self::Osc9),
            Ok("bell") => Some(Self::Bell),
            Err(std::env::VarError::NotPresent) if std::env::var_os("SSH_TTY").is_some() => {
                Some(Self::Bell)
            }
            _ => None,
        }
    }

    pub(super) fn signal(self, provider: i32) -> Option<&'static [u8]> {
        let provider = AgentProvider::try_from(provider).ok()?;
        match (self, provider) {
            (
                Self::Bell,
                AgentProvider::Claude
                | AgentProvider::Codex
                | AgentProvider::Antigravity
                | AgentProvider::Terminal,
            ) => Some(b"\x07"),
            (Self::Osc9, AgentProvider::Claude) => {
                Some(b"\x1b]9;Corvid: Claude response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Codex) => {
                Some(b"\x1b]9;Corvid: Codex response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Antigravity) => {
                Some(b"\x1b]9;Corvid: Antigravity response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Terminal) => {
                Some(b"\x1b]9;Corvid: Terminal response observed\x1b\\")
            }
            (_, AgentProvider::Unspecified) => None,
        }
    }
}

pub(super) fn format_tty_notification(
    notification: &corvid_protocol::wire::TerminalNotification,
) -> String {
    let raw = match (
        notification.title.trim().is_empty(),
        notification.body.trim().is_empty(),
    ) {
        (false, false) => format!(
            "{} - {}",
            notification.title.trim(),
            notification.body.trim().replace('\n', " ")
        ),
        (false, true) => notification.title.trim().to_string(),
        (true, false) => notification.body.trim().replace('\n', " "),
        (true, true) => String::new(),
    };
    raw.chars()
        .filter(|ch| !corvid_core::layout::is_unsafe_display_char(*ch))
        .map(|ch| if ch == ';' { ' ' } else { ch })
        .take(200)
        .collect()
}

pub(super) struct PendingResize {
    pub(super) viewport: Viewport,
    pub(super) request_id: String,
    pub(super) deadline: Instant,
}

pub(super) struct PairingDisplay {
    pub(super) code: Uuid,
    pub(super) deadline: Instant,
}

pub(super) fn wrap_synchronized_frame(ansi: &[u8]) -> Vec<u8> {
    const BEGIN_SYNC: &[u8] = b"\x1b[?2026h";
    const END_SYNC: &[u8] = b"\x1b[?2026l";
    let mut framed = Vec::with_capacity(BEGIN_SYNC.len() + ansi.len() + END_SYNC.len());
    framed.extend_from_slice(BEGIN_SYNC);
    framed.extend_from_slice(ansi);
    framed.extend_from_slice(END_SYNC);
    framed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tty_notification_strips_semicolons_and_unsafe_chars() {
        let notif = corvid_protocol::wire::TerminalNotification {
            title: "9;/cwd\x1b[31m".into(),
            body: "4;1;50\u{202e}".into(),
            ..Default::default()
        };
        let summary = format_tty_notification(&notif);
        assert!(!summary.contains(';'));
        assert!(!summary.contains('\x1b'));
        assert!(!summary.contains('\u{202e}'));
    }
}
