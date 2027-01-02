//! Wire protocol, `CRV1` framing, preflight decoding bounds, version/capability
//! negotiation, snapshot assembly/validation, and local IPC transports.
//!
//! Structured messages use generated Protobuf types in `wire` (`corvid.protocol.v1`)
//! kept separate from `corvid-core` domain types. Keep feature-gated module
//! references in backticks rather than intra-doc links so `--no-default-features`
//! builds produce clean rustdoc.

mod framing;
mod schema;
pub mod snapshot;
mod terminal;
#[cfg(all(
    feature = "compio",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod transport;

#[cfg(feature = "ansi-screen")]
pub use terminal::ansi_screen;

#[cfg(feature = "compio")]
pub use framing::compio::{CompioFrameReader, CompioFrameWriter};

pub use framing::session::{
    CAPABILITY_QUERY, CLIENT_UPGRADE_REQUIRED_CODE, COMMAND_TIMEOUT, CompatibilityDetail,
    CompatibilityStatus, HANDOFF_TIMEOUT, MIN_COMPATIBLE_CLIENT_VERSION,
    MIN_COMPATIBLE_DAEMON_VERSION, PROTOCOL_MAJOR, PROTOCOL_MINOR, PeerRole, ProtocolFault,
    Session, accept_hello, accept_hello_with_compatibility, check_hello_result,
    evaluate_compatibility, hello, hello_with_version,
};
pub use framing::{
    CONTROL_LIMIT, FRAME_PREAMBLE, Frame, FrameError, FrameRole, RENDER_LIMIT, RenderFrame,
    decode_envelope,
};
pub use schema::extension;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use schema::upgrade;
pub use terminal::{dnd, execution_context, history, reported_directory, user_vars};
#[cfg(all(feature = "compio", target_os = "linux"))]
pub use transport::linux;
#[cfg(all(
    feature = "compio",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use transport::local;
#[cfg(all(feature = "compio", target_os = "macos"))]
pub use transport::macos;
#[cfg(all(
    feature = "compio",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use transport::paths;
#[cfg(all(
    feature = "compio",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use transport::subprocess;
#[cfg(all(feature = "compio", any(target_os = "linux", target_os = "macos")))]
pub use transport::unix;
#[cfg(all(feature = "compio", windows))]
pub use transport::windows;

#[allow(clippy::large_enum_variant)]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/corvid.protocol.v1.rs"));
}

/// Support creating new workspaces, tabs, and split panes via `CreateView`.
pub const CREATE_VIEW_CAPABILITY: &str = "create_view.v1";
/// Support explicit shell-env command launches via `CreateView.launch`.
pub const CREATE_VIEW_LAUNCH_CAPABILITY: &str = "create_view.launch.v1";
/// Support manual tab renaming and live OSC pane/tab title publication.
pub const VIEW_TITLES_CAPABILITY: &str = "view_titles.v1";
/// Support closing panes, tabs, and workspaces via `CloseView`.
pub const CLOSE_VIEW_CAPABILITY: &str = "close_view.v1";
/// Support rate-limited read-only previews of sibling panes in the active tab.
pub const PANE_PREVIEW_CAPABILITY: &str = "pane_preview.v1";
/// Support live tab previews while browsing tabs in tab mode.
pub const TAB_PREVIEW_CAPABILITY: &str = "tab_preview.v1";
/// Support bounded terminal scrollback history queries (`TerminalHistory`).
pub const TERMINAL_HISTORY_CAPABILITY: &str = "terminal_history.v1";
/// Support OSC 133/633 shell command-boundary anchors in terminal history.
pub const COMMAND_HISTORY_CAPABILITY: &str = "command_history.v1";
/// Support interactive writer takeover and disconnecting other workspace clients.
pub const SESSION_CLIENTS_CAPABILITY: &str = "session_clients.v1";
/// Support token-authenticated reconnection to an exact previously written terminal.
pub const WRITER_RESUME_CAPABILITY: &str = "writer_resume.v1";
/// Support parking authenticated terminal transports across Desktop host switches.
pub const PARK_TERMINAL_CAPABILITY: &str = "park_terminal.v1";
/// Support acknowledged input-route retirement and lease release on clean detach.
pub const GRACEFUL_DETACH_CAPABILITY: &str = "graceful_detach.v1";
/// User-initiated attaches may resume a writer, including default-shell attaches.
pub const RESUME_ATTACH_CAPABILITY: &str = "attach.resume.v1";
/// Opt in to a single-pane `WorkspaceRestored` reply before attaching to a recoverable empty pane.
pub const ATTACH_RECOVERY_CAPABILITY: &str = "attach.recovery.v1";
/// Native OSC 7577 Program Resume Protocol support (per-PTY token, verified persistence, and restore).
pub const PROGRAM_RESUME_CAPABILITY: &str = "program_resume.v1";
/// Support opt-in disk-backed cold scrollback snapshots (`CVDSNAP1`).
pub const COLD_SNAPSHOT_CAPABILITY: &str = "cold_snapshot.v1";
/// Support write-only OSC 52 clipboard events on the active writer route.
pub const CLIPBOARD_WRITE_CAPABILITY: &str = "clipboard_write.v1";
/// Maximum decoded UTF-8 byte length permitted for an OSC 52 clipboard write (64 KiB).
pub const CLIPBOARD_WRITE_MAX_BYTES: usize = 64 * 1024;

/// Returns `true` when `text` is non-empty, NUL-free, and within `CLIPBOARD_WRITE_MAX_BYTES`.
pub fn valid_clipboard_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= CLIPBOARD_WRITE_MAX_BYTES && !text.contains('\0')
}

/// Minimum spacing between incremental terminal history polls.
pub const TERMINAL_HISTORY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(180);
/// Maximum number of rows included in a single `TerminalHistory` wire response.
pub const TERMINAL_HISTORY_MAX_ROWS: usize = 2048;
/// Maximum serialized budget for a single `TerminalHistory` wire response (192 KiB).
pub const TERMINAL_HISTORY_MAX_BYTES: usize = 192 * 1024;
/// Maximum OSC 133/633 command-boundary anchors retained per terminal.
pub const TERMINAL_HISTORY_MAX_COMMANDS: usize = 256;
/// Support moving a live single-pane tab between workspaces.
pub const MOVE_TAB_CAPABILITY: &str = "move_tab.v1";
/// Support reordering tabs within a workspace.
pub const REORDER_TAB_CAPABILITY: &str = "reorder_tab.v1";
/// Support daemon-composed TUI workspace chrome (header/tabs/overlays).
pub const WORKSPACE_UI_CAPABILITY: &str = "workspace_ui.v1";
/// Support legacy bottom status-bar composition.
pub const STATUS_BAR_CAPABILITY: &str = "status_bar.v1";
/// Support Kitty keyboard disambiguation and overlay-active signaling for TUI palette.
pub const TUI_PALETTE_V2_CAPABILITY: &str = "tui_palette.v2";
/// Support sanitized transient `OSC 9`/`777`/`99` notifications on the active writer route.
pub const TERMINAL_NOTIFICATIONS_CAPABILITY: &str = "terminal_notifications.v1";
/// Support synchronizing Desktop terminal color themes to child PTYs.
pub const TERMINAL_COLORS_SYNC_CAPABILITY: &str = "terminal_colors_sync.v1";
/// Support Kitty graphics PNG payloads and coalesced visible placements.
pub const KITTY_GRAPHICS_CAPABILITY: &str = "kitty_graphics.v1";
/// Support Kitty drag-and-drop (`OSC 72`) negotiation and request relay.
pub const KITTY_DND_CAPABILITY: &str = "kitty_dnd.v1";
/// Support explicit in-place `RestartTerminal` for outdated retained terminal hosts.
pub const TERMINAL_HOST_RESTART_CAPABILITY: &str = "terminal_host_restart.v1";
/// Support Hub Event Bus subscriptions (`HubTopic::Hosts`, `HubTopic::Terminals`).
pub const HUB_EVENTS_CAPABILITY: &str = "hub.events.v1";
/// Support safe Hub query and exact-focus actions (`PeerRole::Hub`).
pub const HUB_ACTIONS_CAPABILITY: &str = "hub.actions.v1";
/// Support allowlisted plugin service bridging over the local Hub socket.
pub const HUB_SERVICES_CAPABILITY: &str = "hub.services.v1";
/// Support ExtensionHost plugin registration, action invocation, and storage RPCs.
pub const EXTENSION_HOST_CAPABILITY: &str = "extension_host.v1";
/// Support cross-plugin local `ServiceBus` calls and event streams.
pub const EXTENSION_SERVICE_BUS_CAPABILITY: &str = "extension_service_bus.v1";
/// Support offscreen `ui.pane` SHM surface negotiation, frames, and input events.
pub const EXTENSION_PLUGIN_PANES_CAPABILITY: &str = "extension_plugin_panes.v1";
/// Support sandboxed read-only plugin config-directory queries.
pub const EXTENSION_CONFIG_READ_CAPABILITY: &str = "extension_config_read.v1";
/// Support routing plugin focus requests into Corvid Desktop windows.
pub const DESKTOP_FOCUS_TARGET_CAPABILITY: &str = "desktop_focus_target.v1";
/// Support workspace-sandboxed file, directory, and git mediation RPCs.
pub const WORKSPACE_MEDIATION_CAPABILITY: &str = "corvid.workspace_mediation.v1";
/// Support request/response `CallService` bridging to remote daemon plugins.
pub const REMOTE_SERVICE_BUS_CAPABILITY: &str = "corvid.remote_service_bus.v1";
/// Support streaming `SubscribeRemoteService` event bridging from remote daemon plugins.
pub const REMOTE_SERVICE_EVENTS_CAPABILITY: &str = "remote_service_events.v1";
/// Support `PaneContent::Plugin` layout nodes, creation, and updates.
pub const PLUGIN_PANES_CAPABILITY: &str = "plugin_panes.v1";
/// Support control-plane plugin pane queries and creation.
pub const CONTROL_PLUGIN_PANES_CAPABILITY: &str = "control_plugin_panes.v1";
/// Support shell-free plugin-managed pane resume registration over control RPCs.
pub const PLUGIN_RESUME_CAPABILITY: &str = "plugin_resume.v1";
pub use extension::{
    MAX_DYNAMIC_COMMANDS_PER_PLUGIN, MAX_GIT_OUTPUT_BYTES, MAX_HTTP_DOMAINS_PER_PLUGIN,
    MAX_LAUNCHER_ARGV_BYTES, MAX_LAUNCHER_ARGV_ITEMS, MAX_PLUGIN_CONFIG_FILE_BYTES,
    MAX_PLUGIN_CONFIG_FILES, MAX_PLUGIN_CONFIG_TOTAL_BYTES, MAX_PLUGIN_PANE_CLIPBOARD_BYTES,
    MAX_PLUGIN_PANE_DIRTY_RECTS, MAX_PLUGIN_PANE_IME_TEXT_BYTES, MAX_PLUGIN_PANE_SHM_NAME_BYTES,
    MAX_PLUGIN_PANE_STATE_BYTES, MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES, MAX_PLUGIN_PANE_SURFACE_DIM,
    MAX_PLUGIN_PANE_TITLE_BYTES, MAX_REMOTE_SERVICE_SUBSCRIPTIONS, MAX_SCM_OUTPUT_BYTES,
    MAX_SERVICE_PAYLOAD_BYTES, MAX_SERVICE_TOPICS_PER_SUB, MAX_SERVICES_PER_PLUGIN,
    MAX_WORKSPACE_DIR_ENTRIES, MAX_WORKSPACE_READ_BYTES, is_shell_wrapper, sanitize_fault_message,
    valid_command_id, valid_command_title, valid_config_subdir, valid_http_domain, valid_item_id,
    valid_launch_plugin_pane, valid_launcher_argv, valid_pane_pixel_rect, valid_pane_shm_name,
    valid_pane_status_summary, valid_plugin_id, valid_plugin_pane_create, valid_plugin_pane_state,
    valid_plugin_pane_state_json, valid_plugin_pane_title, valid_register_plugin_commands,
    valid_service_id, valid_service_method, valid_service_topic, valid_storage_key,
    valid_surface_dimensions, valid_view_kind, valid_workspace_relative_path,
};
/// Maximum encoded PNG payload size for a single Kitty graphics image.
pub const TERMINAL_IMAGE_MAX_BYTES: usize = RENDER_LIMIT - 64 * 1024;
/// Maximum pixel width or height allowed for a Kitty graphics image.
pub const TERMINAL_IMAGE_MAX_DIMENSION: u32 = 4096;
/// Maximum decoded RGBA byte size allowed for a Kitty graphics image (32 MiB).
pub const TERMINAL_IMAGE_MAX_DECODED_BYTES: usize = 32 * 1024 * 1024;
/// Maximum PNG bytes sent per `TerminalImage` chunk frame (192 KiB).
pub const TERMINAL_IMAGE_CHUNK_BYTES: usize = 192 * 1024;
/// Maximum coalesced visible Kitty image placements emitted per render frame.
pub const TERMINAL_IMAGE_MAX_PLACEMENTS: usize = 256;
/// Maximum wrapped-row entries carried in a `RenderHeader`.
pub const TERMINAL_RENDER_MAX_WRAPPED_ROWS: usize = 512;

/// Per-frame terminal mode, palette, graphics, and overlay metadata attached to a render frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TerminalFrameMeta {
    pub wheel_encoding: wire::WheelEncoding,
    pub mouse_tracking: Option<wire::MouseTrackingMode>,
    pub alternate_screen: Option<bool>,
    pub terminal_colors: Option<wire::TerminalColors>,
    pub pointer_shape: Option<wire::PointerShape>,
    pub kitty_keyboard_flags: u32,
    pub focus_events: bool,
    pub sgr_pixels_mouse: bool,
    pub image_placements: Vec<wire::TerminalImagePlacement>,
    pub dnd_accept_mimes: Vec<String>,
    pub tui_overlay_active: bool,
}
/// Maximum UTF-8 byte length for a terminal notification identifier.
pub const TERMINAL_NOTIFICATION_MAX_ID_BYTES: usize = 128;
/// Maximum UTF-8 byte length for a terminal notification title.
pub const TERMINAL_NOTIFICATION_MAX_TITLE_BYTES: usize = 256;
/// Maximum UTF-8 byte length for a terminal notification body.
pub const TERMINAL_NOTIFICATION_MAX_BODY_BYTES: usize = 1024;

/// Validates field bounds, control-character safety, and action requirements for a notification.
pub fn valid_terminal_notification(notification: &wire::TerminalNotification) -> bool {
    let valid_id = notification.id.len() <= TERMINAL_NOTIFICATION_MAX_ID_BYTES
        && !notification
            .id
            .chars()
            .any(|ch| ch.is_control() || ch == '\0');
    let valid_title = notification.title.len() <= TERMINAL_NOTIFICATION_MAX_TITLE_BYTES
        && !notification.title.chars().any(char::is_control);
    let valid_body = notification.body.len() <= TERMINAL_NOTIFICATION_MAX_BODY_BYTES
        && !notification
            .body
            .chars()
            .any(|ch| ch.is_control() && ch != '\n');
    if !valid_id || !valid_title || !valid_body {
        return false;
    }
    match wire::TerminalNotificationAction::try_from(notification.action).ok() {
        Some(wire::TerminalNotificationAction::Show) => {
            !notification.title.is_empty() || !notification.body.is_empty()
        }
        Some(wire::TerminalNotificationAction::Close) => !notification.id.is_empty(),
        _ => false,
    }
}
/// Support attaching to a workspace's default shell when no live terminal exists.
pub const DEFAULT_SHELL_CAPABILITY: &str = "default_shell.v1";
/// Support authenticated daemon replacement via the local upgrade socket.
pub const DAEMON_UPGRADE_CAPABILITY: &str = "daemon_upgrade.v1";
/// Support live terminal-host handoff across daemon upgrades.
pub const DAEMON_HANDOFF_CAPABILITY: &str = "daemon_handoff.v1";

pub const DEFAULT_TERMINAL_BACKGROUND_RGB: u32 = 0x1c1c20;
pub const DEFAULT_TERMINAL_FOREGROUND_RGB: u32 = 0xd4d4d8;
pub const DEFAULT_ANSI_PALETTE_16: [u32; 16] = [
    0x000000, 0xeb777d, 0x0dbc79, 0xe5e510, 0x6ca9ec, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xffa0a5, 0x23d18b, 0xf5f543, 0x9ccbff, 0xd670d6, 0x29b8db, 0xffffff,
];

/// Returns the full 256-color palette derived from optional 16-entry ANSI base colors.
pub fn default_palette_256(ansi_16: Option<&[u32]>) -> [u32; 256] {
    let mut palette = [0u32; 256];
    let base_16 = ansi_16
        .filter(|colors| colors.len() == 16)
        .unwrap_or(&DEFAULT_ANSI_PALETTE_16);
    palette[..16].copy_from_slice(base_16);
    let levels = [0u32, 95, 135, 175, 215, 255];
    for (offset, slot) in palette[16..232].iter_mut().enumerate() {
        let r = levels[offset / 36];
        let g = levels[(offset / 6) % 6];
        let b = levels[offset % 6];
        *slot = (r << 16) | (g << 8) | b;
    }
    for (offset, slot) in palette[232..256].iter_mut().enumerate() {
        let gray = 8 + (offset as u32) * 10;
        *slot = (gray << 16) | (gray << 8) | gray;
    }
    palette
}

/// Validates that terminal color fields are 24-bit RGB values with unique palette overrides.
pub fn valid_terminal_colors(colors: &wire::TerminalColors) -> bool {
    let valid_base = colors.foreground_rgb.is_none_or(|rgb| rgb <= 0x00ff_ffff)
        && colors.background_rgb.is_none_or(|rgb| rgb <= 0x00ff_ffff)
        && colors.cursor_rgb.is_none_or(|rgb| rgb <= 0x00ff_ffff)
        && (colors.ansi_palette.is_empty()
            || (colors.ansi_palette.len() == 16
                && colors.ansi_palette.iter().all(|&rgb| rgb <= 0x00ff_ffff)));
    if !valid_base || colors.extended_palette.len() > 240 {
        return false;
    }
    let mut seen = [false; 256];
    for entry in &colors.extended_palette {
        if !(16..=255).contains(&entry.index) || entry.rgb > 0x00ff_ffff {
            return false;
        }
        let slot = &mut seen[entry.index as usize];
        if *slot {
            return false;
        }
        *slot = true;
    }
    true
}

pub fn terminal_colors_is_dark_rgb(rgb: u32) -> bool {
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    299 * r + 587 * g + 114 * b < 128_000
}

pub fn terminal_colors_is_dark(colors: &wire::TerminalColors) -> Option<bool> {
    colors
        .dark_mode
        .or_else(|| colors.background_rgb.map(terminal_colors_is_dark_rgb))
}

/// Formats a human-readable description for a held abnormally exited terminal.
pub fn format_exit_status(status: &wire::TerminalExitStatus) -> String {
    match status.signal.as_deref().filter(|signal| !signal.is_empty()) {
        Some(signal) => format!("Process terminated by {signal}"),
        None => format!("Process exited with code {}", status.exit_code),
    }
}

/// Formats a compact status badge for a held abnormally exited terminal.
pub fn format_exit_badge(status: &wire::TerminalExitStatus) -> String {
    match status.signal.as_deref().filter(|signal| !signal.is_empty()) {
        Some(signal) => format!("Exited ({signal})"),
        None => format!("Exited ({})", status.exit_code),
    }
}

/// Maximum UTF-8 byte length for a sanitized OSC 8 hyperlink URI.
pub const MAX_HYPERLINK_URI_BYTES: usize = 2048;
/// Maximum UTF-8 byte length for a sanitized OSC 8 hyperlink ID.
pub const MAX_HYPERLINK_ID_BYTES: usize = 256;

/// Validated, control/bidi-free OSC 8 hyperlink target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyperlink {
    pub uri: String,
    pub id: Option<String>,
}

/// Validates and strips unsafe characters from an OSC 8 hyperlink URI and optional ID.
pub fn sanitize_hyperlink(uri: &str, id: Option<&str>) -> Option<Hyperlink> {
    if uri.is_empty() || uri.len() > MAX_HYPERLINK_URI_BYTES || uri.chars().any(is_unsafe_char) {
        return None;
    }
    let id = match id.filter(|id| !id.is_empty()) {
        Some(id) => {
            if id.len() > MAX_HYPERLINK_ID_BYTES
                || id
                    .chars()
                    .any(|ch| is_unsafe_char(ch) || ch == ';' || ch == ':')
            {
                return None;
            }
            Some(id.to_owned())
        }
        None => None,
    };
    Some(Hyperlink {
        uri: uri.to_owned(),
        id,
    })
}

pub(crate) fn is_unsafe_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn is_endpoint_absent(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if cause.downcast_ref::<nix::errno::Errno>() == Some(&nix::errno::Errno::ENOENT) {
            return true;
        }
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| {
                io_err.kind() == std::io::ErrorKind::NotFound
                    || (cfg!(any(target_os = "linux", target_os = "macos"))
                        && io_err.kind() == std::io::ErrorKind::ConnectionRefused)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_terminal_colors_bounds_and_palette_length() {
        let valid = wire::TerminalColors {
            foreground_rgb: Some(DEFAULT_TERMINAL_FOREGROUND_RGB),
            background_rgb: Some(DEFAULT_TERMINAL_BACKGROUND_RGB),
            ansi_palette: DEFAULT_ANSI_PALETTE_16.to_vec(),
            dark_mode: Some(true),
            cursor_rgb: Some(0xff8800),
            extended_palette: vec![wire::PaletteOverride {
                index: 196,
                rgb: 0x112233,
            }],
        };
        assert!(valid_terminal_colors(&valid));
        assert!(!valid_terminal_colors(&wire::TerminalColors {
            cursor_rgb: Some(0x0100_0000),
            ..Default::default()
        }));
        assert_eq!(terminal_colors_is_dark(&valid), Some(true));
        assert_eq!(
            terminal_colors_is_dark(&wire::TerminalColors {
                background_rgb: Some(0xf5f5f5),
                ..Default::default()
            }),
            Some(false)
        );

        let bad_rgb = wire::TerminalColors {
            foreground_rgb: Some(0x0100_0000),
            ..Default::default()
        };
        assert!(!valid_terminal_colors(&bad_rgb));

        let bad_palette_len = wire::TerminalColors {
            ansi_palette: vec![0x112233; 8],
            ..Default::default()
        };
        assert!(!valid_terminal_colors(&bad_palette_len));

        assert!(!valid_terminal_colors(&wire::TerminalColors {
            extended_palette: vec![wire::PaletteOverride {
                index: 15,
                rgb: 0x112233,
            }],
            ..Default::default()
        }));
        assert!(!valid_terminal_colors(&wire::TerminalColors {
            extended_palette: vec![wire::PaletteOverride {
                index: 256,
                rgb: 0x112233,
            }],
            ..Default::default()
        }));
        assert!(!valid_terminal_colors(&wire::TerminalColors {
            extended_palette: vec![wire::PaletteOverride {
                index: 196,
                rgb: 0x0100_0000,
            }],
            ..Default::default()
        }));
        assert!(!valid_terminal_colors(&wire::TerminalColors {
            extended_palette: vec![
                wire::PaletteOverride {
                    index: 196,
                    rgb: 0x112233,
                },
                wire::PaletteOverride {
                    index: 196,
                    rgb: 0x445566,
                },
            ],
            ..Default::default()
        }));
    }

    #[test]
    fn builds_default_256_palette_with_optional_ansi_16() {
        let defaults = default_palette_256(None);
        assert_eq!(defaults[..16], DEFAULT_ANSI_PALETTE_16);
        assert_eq!(defaults[16], 0x000000);
        assert_eq!(defaults[196], 0xff0000);
        assert_eq!(defaults[231], 0xffffff);
        assert_eq!(defaults[232], 0x080808);
        assert_eq!(defaults[255], 0xeeeeee);

        let custom_16 = [0x123456; 16];
        let customized = default_palette_256(Some(&custom_16));
        assert_eq!(customized[..16], custom_16);
        assert_eq!(customized[196], 0xff0000);
        assert_eq!(customized[232], 0x080808);
    }

    #[test]
    fn validates_terminal_notification_fields_and_actions() {
        let valid_show = wire::TerminalNotification {
            id: "build-1".into(),
            title: "Build finished".into(),
            body: "0 errors\n2 warnings".into(),
            action: wire::TerminalNotificationAction::Show.into(),
            ..Default::default()
        };
        assert!(valid_terminal_notification(&valid_show));

        let valid_close = wire::TerminalNotification {
            id: "build-1".into(),
            action: wire::TerminalNotificationAction::Close.into(),
            ..Default::default()
        };
        assert!(valid_terminal_notification(&valid_close));

        let empty_show = wire::TerminalNotification {
            action: wire::TerminalNotificationAction::Show.into(),
            ..Default::default()
        };
        assert!(!valid_terminal_notification(&empty_show));

        let empty_close = wire::TerminalNotification {
            action: wire::TerminalNotificationAction::Close.into(),
            ..Default::default()
        };
        assert!(!valid_terminal_notification(&empty_close));

        let control_title = wire::TerminalNotification {
            title: "bad\x1b]9;".into(),
            action: wire::TerminalNotificationAction::Show.into(),
            ..Default::default()
        };
        assert!(!valid_terminal_notification(&control_title));
    }

    #[test]
    fn formats_exit_status_and_badge_consistently() {
        let code_exit = wire::TerminalExitStatus {
            exit_code: 127,
            signal: None,
        };
        assert_eq!(
            format_exit_status(&code_exit),
            "Process exited with code 127"
        );
        assert_eq!(format_exit_badge(&code_exit), "Exited (127)");

        let signal_exit = wire::TerminalExitStatus {
            exit_code: 137,
            signal: Some("SIGKILL".into()),
        };
        assert_eq!(
            format_exit_status(&signal_exit),
            "Process terminated by SIGKILL"
        );
        assert_eq!(format_exit_badge(&signal_exit), "Exited (SIGKILL)");
    }
}
