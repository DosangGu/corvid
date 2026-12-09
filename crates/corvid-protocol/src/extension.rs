use crate::wire::{PresentPluginLauncher, UpsertToolbarItem};

pub const MAX_SERVICES_PER_PLUGIN: usize = 8;
pub const MAX_SERVICE_TOPICS_PER_SUB: usize = 32;
pub const MAX_SERVICE_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_LAUNCHER_ITEMS: usize = 32;

pub fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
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
            valid_item_id(&item.id)
                && valid_text(&item.label, 64)
                && item
                    .detail
                    .as_deref()
                    .is_none_or(|detail| valid_text(detail, 128))
                && crate::valid_provider_id(&item.provider_id)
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
            }],
        };
        assert!(valid_plugin_launcher(&valid_launcher));

        let mut bad_provider = valid_launcher;
        bad_provider.items[0].provider_id = "Bad/Id".into();
        assert!(!valid_plugin_launcher(&bad_provider));
    }
}
