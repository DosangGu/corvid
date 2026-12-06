use crate::wire::UpsertToolbarItem;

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
}
