//! Bounded validation helpers and limits for ExtensionHost, ServiceBus, and
//! plugin-pane wire messages.
//!
//! Enforces identifier rules, payload size caps, shell-wrapper rejection
//! (`is_shell_wrapper`) for shell-free launches/resumes, and control-character
//! scrubbing (`sanitize_fault_message`).

use std::collections::BTreeSet;

use crate::wire::{
    LaunchPluginPane, PanePixelRect, PluginLaunchTarget, PluginPaneCreate, PluginPaneState,
    RegisterPluginCommands,
};

pub const MAX_SERVICES_PER_PLUGIN: usize = 8;
pub const MAX_REMOTE_SERVICE_SUBSCRIPTIONS: usize = 32;
pub const MAX_SERVICE_TOPICS_PER_SUB: usize = 32;
pub const MAX_SERVICE_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_DYNAMIC_COMMANDS_PER_PLUGIN: usize = 64;
pub const MAX_LAUNCHER_ARGV_ITEMS: usize = 32;
pub const MAX_LAUNCHER_ARGV_BYTES: usize = 4096;

const SHELL_WRAPPERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "ash",
    "busybox",
    "env",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
];
pub const MAX_HTTP_DOMAINS_PER_PLUGIN: usize = 8;
pub const MAX_WORKSPACE_READ_BYTES: usize = 192 * 1024;
pub const MAX_WORKSPACE_DIR_ENTRIES: usize = 512;
pub const MAX_GIT_OUTPUT_BYTES: usize = 192 * 1024;
pub const MAX_SCM_OUTPUT_BYTES: usize = 192 * 1024;
pub const MAX_PLUGIN_PANE_STATE_BYTES: usize = 4 * 1024;
pub const MAX_PLUGIN_PANE_TITLE_BYTES: usize = 128;
pub const MAX_PLUGIN_PANE_SURFACE_DIM: u32 = 4096;
pub const MAX_PLUGIN_PANE_DIRTY_RECTS: usize = 32;
pub const MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES: usize = 256;
pub const MAX_PLUGIN_PANE_IME_TEXT_BYTES: usize = 4096;
pub const MAX_PLUGIN_PANE_CLIPBOARD_BYTES: usize = 64 * 1024;
pub const MAX_PLUGIN_PANE_SHM_NAME_BYTES: usize = 128;
pub const MAX_PLUGIN_CONFIG_FILES: usize = 32;
pub const MAX_PLUGIN_CONFIG_FILE_BYTES: usize = 16 * 1024;
pub const MAX_PLUGIN_CONFIG_TOTAL_BYTES: usize = 192 * 1024;

pub fn sanitize_fault_message(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len().min(512));
    let mut prev_space = false;
    for ch in msg.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch == ' ' {
            if out.is_empty() || prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if out.len() + ch.len_utf8() > 512 {
            break;
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        "operation failed".to_owned()
    } else {
        out
    }
}

pub fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && !id.starts_with('-')
        && !id.ends_with('.')
        && !id.contains("..")
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-' || b == b'_'
        })
}

pub fn valid_item_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn valid_service_id(id: &str) -> bool {
    valid_plugin_id(id)
}

pub fn valid_service_method(name: &str) -> bool {
    valid_plugin_id(name)
}

pub fn valid_service_topic(topic: &str) -> bool {
    valid_plugin_id(topic)
}

pub fn valid_command_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn valid_command_title(title: &str) -> bool {
    !title.is_empty() && title.len() <= 96 && !title.chars().any(char::is_control)
}

pub fn valid_storage_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains("..")
        && !key.starts_with('.')
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

pub fn valid_config_subdir(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value != "plugins"
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn valid_http_domain(domain: &str) -> bool {
    if domain.is_empty()
        || domain.len() > 253
        || domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || !domain.contains('.')
        || domain.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub fn valid_workspace_relative_path(path: &str, allow_empty: bool) -> bool {
    if path.is_empty() {
        return allow_empty;
    }
    if path.len() > 1024
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    !path.split(['/', '\\']).any(|seg| seg == "..")
}

pub fn is_shell_wrapper(cmd: &str) -> bool {
    SHELL_WRAPPERS.contains(&cmd.to_ascii_lowercase().as_str())
}

pub fn valid_launcher_argv(argv: &[String]) -> bool {
    if argv.is_empty() || argv.len() > MAX_LAUNCHER_ARGV_ITEMS {
        return false;
    }
    let total_bytes: usize = argv.iter().map(String::len).sum();
    if total_bytes > MAX_LAUNCHER_ARGV_BYTES {
        return false;
    }
    if argv.iter().any(|arg| arg.chars().any(char::is_control)) {
        return false;
    }
    let program = &argv[0];
    !program.is_empty()
        && !program.starts_with('-')
        && !program.contains(['/', '\\', ':'])
        && !program.chars().any(char::is_whitespace)
        && !is_shell_wrapper(program)
}

pub fn valid_register_plugin_commands(req: &RegisterPluginCommands) -> bool {
    if !valid_plugin_id(&req.plugin_id) || req.commands.len() > MAX_DYNAMIC_COMMANDS_PER_PLUGIN {
        return false;
    }
    let mut seen_ids = BTreeSet::new();
    req.commands.iter().all(|cmd| {
        valid_command_id(&cmd.id)
            && valid_command_title(&cmd.title)
            && cmd.action_id.as_deref().is_none_or(valid_command_id)
            && seen_ids.insert(cmd.id.as_str())
    })
}

fn valid_optional_uuid(raw: Option<&str>) -> bool {
    raw.is_none_or(|value| uuid::Uuid::parse_str(value).is_ok())
}

pub fn valid_launch_plugin_pane(req: &LaunchPluginPane) -> bool {
    valid_plugin_id(&req.plugin_id)
        && !req.label.is_empty()
        && req.label.len() <= 64
        && !req.label.chars().any(char::is_control)
        && valid_launcher_argv(&req.argv)
        && PluginLaunchTarget::try_from(req.target).is_ok()
        && valid_optional_uuid(req.host_id.as_deref())
        && valid_optional_uuid(req.workspace_id.as_deref())
}

pub fn valid_view_kind(kind: &str) -> bool {
    valid_plugin_id(kind)
}

pub fn valid_plugin_pane_title(title: &str) -> bool {
    !title.is_empty()
        && title.len() <= MAX_PLUGIN_PANE_TITLE_BYTES
        && !title.chars().any(crate::is_unsafe_char)
}

pub fn valid_plugin_pane_state_json(state_json: &str) -> bool {
    state_json.len() <= MAX_PLUGIN_PANE_STATE_BYTES
        && !state_json.contains('\0')
        && serde_json::from_str::<serde_json::Value>(state_json).is_ok()
}

pub fn valid_plugin_pane_state(state: &PluginPaneState) -> bool {
    valid_plugin_id(&state.plugin_id)
        && valid_view_kind(&state.view_kind)
        && state
            .state_json
            .as_deref()
            .is_none_or(valid_plugin_pane_state_json)
        && state
            .status_summary
            .as_deref()
            .is_none_or(valid_pane_status_summary)
}

pub fn valid_plugin_pane_create(create: &PluginPaneCreate) -> bool {
    valid_plugin_id(&create.plugin_id)
        && valid_view_kind(&create.view_kind)
        && create.title.as_deref().is_none_or(valid_plugin_pane_title)
        && create
            .state_json
            .as_deref()
            .is_none_or(valid_plugin_pane_state_json)
}

pub fn valid_surface_dimensions(width_px: u32, height_px: u32) -> bool {
    (1..=MAX_PLUGIN_PANE_SURFACE_DIM).contains(&width_px)
        && (1..=MAX_PLUGIN_PANE_SURFACE_DIM).contains(&height_px)
}

pub fn valid_pane_shm_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_PLUGIN_PANE_SHM_NAME_BYTES || name.contains('\0') {
        return false;
    }
    if let Some(rest) = name.strip_prefix("/cvp-") {
        name.len() <= 31
            && !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'_')
    } else if let Some(rest) = name.strip_prefix(r"Local\corvid-pane-") {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'_')
    } else {
        false
    }
}

pub fn valid_pane_status_summary(summary: &str) -> bool {
    summary.len() <= MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES
        && !summary.chars().any(crate::is_unsafe_char)
}

pub fn valid_pane_pixel_rect(rect: &PanePixelRect, width_px: u32, height_px: u32) -> bool {
    rect.width > 0
        && rect.height > 0
        && rect
            .x
            .checked_add(rect.width)
            .is_some_and(|end_x| end_x <= width_px)
        && rect
            .y
            .checked_add(rect.height)
            .is_some_and(|end_y| end_y <= height_px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_plugin_ids() {
        assert!(valid_plugin_id("corvid.agent-deck"));
        assert!(valid_plugin_id("my_plugin-1"));
        assert!(!valid_plugin_id(""));
        assert!(!valid_plugin_id(".leading-dot"));
        assert!(!valid_plugin_id("trailing-dot."));
        assert!(!valid_plugin_id("bad..dots"));
        assert!(!valid_plugin_id("UpperCase"));
        assert!(!valid_plugin_id("bad/slash"));
        assert!(!valid_plugin_id(&"a".repeat(65)));
    }

    #[test]
    fn validates_service_ids_methods_topics_and_commands() {
        assert!(valid_service_id("ai.agents.v1"));
        assert!(valid_service_id("corvid.sessions_v2"));
        assert!(!valid_service_id(""));
        assert!(!valid_service_id(".leading"));
        assert!(!valid_service_id("trailing."));
        assert!(!valid_service_id("bad..dots"));
        assert!(!valid_service_id("Upper"));

        assert!(valid_service_method("list_providers"));
        assert!(valid_service_method("agent.launch"));
        assert!(!valid_service_method("bad/method"));

        assert!(valid_service_topic("agents.updated"));
        assert!(!valid_service_topic(""));

        let max_provider_id = "a".repeat(64);
        assert!(valid_command_id(&format!("launch-{max_provider_id}")));
        assert!(valid_command_title(&format!("Launch {max_provider_id}")));
        assert!(!valid_command_id(""));
        assert!(!valid_command_id("UpperCase"));
        assert!(!valid_command_title(""));
        assert!(!valid_command_title("bad\ntitle"));

        let valid_commands = RegisterPluginCommands {
            plugin_id: "corvid.ai-agents".into(),
            commands: vec![crate::wire::PluginCommandContribution {
                id: "launch-claude".into(),
                title: "Launch Claude Code".into(),
                action_id: None,
            }],
        };
        assert!(valid_register_plugin_commands(&valid_commands));

        let mut dup_commands = valid_commands.clone();
        dup_commands
            .commands
            .push(crate::wire::PluginCommandContribution {
                id: "launch-claude".into(),
                title: "Duplicate".into(),
                action_id: None,
            });
        assert!(!valid_register_plugin_commands(&dup_commands));

        let valid_launch = LaunchPluginPane {
            plugin_id: "corvid.ai-agents".into(),
            label: "Claude Code".into(),
            argv: vec!["claude".into()],
            target: PluginLaunchTarget::NewTab as i32,
            host_id: None,
            workspace_id: None,
        };
        assert!(valid_launch_plugin_pane(&valid_launch));

        let mut targeted_launch = valid_launch.clone();
        targeted_launch.host_id = Some("00000000-0000-4000-8000-000000000001".into());
        targeted_launch.workspace_id = Some("00000000-0000-4000-8000-000000000002".into());
        assert!(valid_launch_plugin_pane(&targeted_launch));

        let mut bad_host_launch = valid_launch.clone();
        bad_host_launch.host_id = Some("not-a-uuid".into());
        assert!(!valid_launch_plugin_pane(&bad_host_launch));

        let mut bad_ws_launch = valid_launch.clone();
        bad_ws_launch.workspace_id = Some("not-a-uuid".into());
        assert!(!valid_launch_plugin_pane(&bad_ws_launch));

        let mut shell_launch = valid_launch.clone();
        shell_launch.argv = vec!["bash".into(), "-c".into(), "id".into()];
        assert!(!valid_launch_plugin_pane(&shell_launch));

        let mut empty_launch = valid_launch;
        empty_launch.argv.clear();
        assert!(!valid_launch_plugin_pane(&empty_launch));

        assert!(valid_launcher_argv(&[
            "claude".into(),
            "--model".into(),
            "opus".into()
        ]));
        assert!(!valid_launcher_argv(&[]));
        for bad in [
            vec!["sh".into()],
            vec!["BASH".into(), "-lc".into(), "id".into()],
            vec!["pwsh.exe".into()],
            vec!["/bin/sh".into()],
            vec!["../claude".into()],
            vec![r"C:\claude.exe".into()],
            vec!["-flag".into()],
            vec!["claude".into(), "bad\0arg".into()],
        ] {
            assert!(!valid_launcher_argv(&bad), "should reject {bad:?}");
        }
        assert!(!valid_launcher_argv(&vec!["claude".into(); 33]));
        assert!(!valid_launcher_argv(&[
            "claude".into(),
            "x".repeat(MAX_LAUNCHER_ARGV_BYTES),
        ]));
    }

    #[test]
    fn validates_storage_keys_and_http_domains() {
        assert!(valid_storage_key("pr_review:last_repo"));
        assert!(valid_storage_key("cache.v1"));
        assert!(!valid_storage_key(""));
        assert!(!valid_storage_key(".hidden"));
        assert!(!valid_storage_key("bad..key"));
        assert!(!valid_storage_key("bad/slash"));

        assert!(valid_http_domain("api.github.com"));
        assert!(valid_http_domain("sub-1.example.co.uk"));
        assert!(!valid_http_domain(""));
        assert!(!valid_http_domain("localhost"));
        assert!(!valid_http_domain("app.localhost"));
        assert!(!valid_http_domain("127.0.0.1"));
        assert!(!valid_http_domain("*.github.com"));
        assert!(!valid_http_domain("API.github.com"));
        assert!(!valid_http_domain("api.github.com:443"));
        assert!(!valid_http_domain("https://api.github.com"));

        assert!(valid_workspace_relative_path("src/main.rs", false));
        assert!(valid_workspace_relative_path("", true));
        assert!(!valid_workspace_relative_path("", false));
        assert!(!valid_workspace_relative_path("/etc/passwd", false));
        assert!(!valid_workspace_relative_path("../secret", false));
        assert!(!valid_workspace_relative_path("a/../b", false));
        assert!(!valid_workspace_relative_path("C:\\Windows", false));
    }

    #[test]
    fn validates_offscreen_pane_surface_bounds_and_shm_names() {
        assert!(valid_surface_dimensions(1, 1));
        assert!(valid_surface_dimensions(4096, 4096));
        assert!(!valid_surface_dimensions(0, 100));
        assert!(!valid_surface_dimensions(100, 0));
        assert!(!valid_surface_dimensions(4097, 100));

        assert!(valid_pane_shm_name("/cvp-0123456789abcdef01234567"));
        assert!(valid_pane_shm_name(
            r"Local\corvid-pane-0123456789abcdef0123456789abcdef"
        ));
        assert!(!valid_pane_shm_name("/tmp/evil"));
        assert!(!valid_pane_shm_name(
            "/cvp-0123456789abcdef0123456789abcdef"
        ));
        assert!(!valid_pane_shm_name("/cvp-bad\0name"));

        assert!(valid_pane_status_summary("src/lib.rs:42 · Step 3/7"));
        assert!(!valid_pane_status_summary("bad\x1b[31m"));
        assert!(!valid_pane_status_summary(&"x".repeat(257)));

        let rect = PanePixelRect {
            x: 10,
            y: 20,
            width: 90,
            height: 80,
        };
        assert!(valid_pane_pixel_rect(&rect, 100, 100));
        assert!(!valid_pane_pixel_rect(&rect, 99, 100));
        assert!(!valid_pane_pixel_rect(
            &PanePixelRect {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            },
            100,
            100,
        ));
    }
}
