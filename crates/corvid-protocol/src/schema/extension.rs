use crate::wire::{PresentPluginLauncher, UpsertToolbarItem};

pub const MAX_SERVICES_PER_PLUGIN: usize = 8;
pub const MAX_SERVICE_TOPICS_PER_SUB: usize = 32;
pub const MAX_SERVICE_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_LAUNCHER_ITEMS: usize = 32;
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

pub fn valid_toolbar_item(item: &UpsertToolbarItem) -> bool {
    valid_plugin_id(&item.plugin_id)
        && valid_item_id(&item.item_id)
        && !item.label.is_empty()
        && item.label.len() <= 64
        && !item.label.chars().any(char::is_control)
        && valid_item_id(&item.action_id)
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

pub fn valid_leader_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() != 1 {
        return false;
    }
    let byte = bytes[0];
    if !(byte.is_ascii_lowercase() || byte.is_ascii_digit()) {
        return false;
    }
    !matches!(byte, b'w' | b't' | b'p')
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

pub fn valid_plugin_launcher(launcher: &PresentPluginLauncher) -> bool {
    let valid_text = |s: &str, max_len: usize| {
        !s.is_empty() && s.len() <= max_len && !s.chars().any(char::is_control)
    };
    valid_plugin_id(&launcher.plugin_id)
        && valid_text(&launcher.title, 64)
        && launcher
            .subtitle
            .as_deref()
            .is_none_or(|sub| valid_text(sub, 128))
        && launcher.leader_key.as_deref().is_none_or(valid_leader_key)
        && launcher.items.len() <= MAX_LAUNCHER_ITEMS
        && launcher.items.iter().all(|item| {
            let valid_target = if !item.argv.is_empty() {
                valid_launcher_argv(&item.argv)
                    && (item.provider_id.is_empty() || crate::valid_provider_id(&item.provider_id))
            } else {
                crate::valid_provider_id(&item.provider_id)
            };
            valid_item_id(&item.id)
                && valid_text(&item.label, 64)
                && item
                    .detail
                    .as_deref()
                    .is_none_or(|detail| valid_text(detail, 128))
                && valid_target
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_plugin_ids_and_toolbar_items() {
        assert!(valid_plugin_id("corvid.agent-deck"));
        assert!(valid_plugin_id("my_plugin-1"));
        assert!(!valid_plugin_id(""));
        assert!(!valid_plugin_id(".leading-dot"));
        assert!(!valid_plugin_id("trailing-dot."));
        assert!(!valid_plugin_id("bad..dots"));
        assert!(!valid_plugin_id("UpperCase"));
        assert!(!valid_plugin_id("bad/slash"));
        assert!(!valid_plugin_id(&"a".repeat(65)));

        let valid = UpsertToolbarItem {
            plugin_id: "corvid.agent-deck".into(),
            item_id: "agents-button".into(),
            label: "Agents · 2 need input".into(),
            badge_count: 2,
            highlighted: true,
            action_id: "open_surface".into(),
        };
        assert!(valid_toolbar_item(&valid));

        let mut bad_label = valid.clone();
        bad_label.label = "bad\nlabel".into();
        assert!(!valid_toolbar_item(&bad_label));

        let mut bad_action = valid;
        bad_action.action_id = "bad/action".into();
        assert!(!valid_toolbar_item(&bad_action));
    }

    #[test]
    fn validates_service_ids_methods_topics_and_leader_keys() {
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

        assert!(valid_leader_key("a"));
        assert!(valid_leader_key("1"));
        assert!(valid_leader_key("z"));
        assert!(!valid_leader_key("w"));
        assert!(!valid_leader_key("t"));
        assert!(!valid_leader_key("p"));
        assert!(!valid_leader_key("?"));
        assert!(!valid_leader_key("A"));
        assert!(!valid_leader_key("ab"));
        assert!(!valid_leader_key(""));

        let valid_launcher = PresentPluginLauncher {
            plugin_id: "corvid.ai-agents".into(),
            title: "Launch agent".into(),
            subtitle: None,
            leader_key: Some("a".into()),
            items: vec![crate::wire::PluginLauncherItem {
                id: "claude".into(),
                label: "Claude Code".into(),
                detail: Some("claude".into()),
                provider_id: "claude".into(),
                argv: vec!["claude".into()],
            }],
        };
        assert!(valid_plugin_launcher(&valid_launcher));

        let argv_only = PresentPluginLauncher {
            plugin_id: "corvid.tools".into(),
            title: "Tools".into(),
            subtitle: None,
            leader_key: Some("o".into()),
            items: vec![crate::wire::PluginLauncherItem {
                id: "lazygit".into(),
                label: "Lazygit".into(),
                detail: Some("lazygit".into()),
                provider_id: String::new(),
                argv: vec!["lazygit".into(), "--filter".into(), "status".into()],
            }],
        };
        assert!(valid_plugin_launcher(&argv_only));

        let mut shell_argv = argv_only;
        shell_argv.items[0].argv = vec!["bash".into(), "-c".into(), "id".into()];
        assert!(!valid_plugin_launcher(&shell_argv));

        let mut bad_provider = valid_launcher;
        bad_provider.items[0].provider_id = "Bad/Id".into();
        assert!(!valid_plugin_launcher(&bad_provider));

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
}
