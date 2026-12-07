use std::collections::HashMap;

use corvid_plugin_sdk::{
    AgentBadge, HostClient, HubClient, HubEvent, HubTopic, PluginPermission, ToolbarItem,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (host, _events) =
        HostClient::connect_from_env(&[PluginPermission::ReadAgents, PluginPermission::UiToolbar])?;
    let hub = HubClient::connect_default("example.needs-input-badge")?;
    let mut sub = hub.subscribe(&[HubTopic::Agents], true)?;

    let mut badges: HashMap<corvid_plugin_sdk::AgentKey, AgentBadge> = HashMap::new();
    for event in sub.initial_events() {
        apply_event(&mut badges, event);
    }
    publish_count(&host, &badges)?;

    while let Some(batch) = sub.next_batch()? {
        for event in &batch {
            apply_event(&mut badges, event);
        }
        publish_count(&host, &badges)?;
    }
    Ok(())
}

fn apply_event(badges: &mut HashMap<corvid_plugin_sdk::AgentKey, AgentBadge>, event: &HubEvent) {
    match event {
        HubEvent::AgentUpserted(agent) => {
            badges.insert(agent.key, agent.badge);
        }
        HubEvent::AgentRemoved { key } => {
            badges.remove(key);
        }
        _ => {}
    }
}

fn publish_count(
    host: &HostClient,
    badges: &HashMap<corvid_plugin_sdk::AgentKey, AgentBadge>,
) -> Result<(), corvid_plugin_sdk::SdkError> {
    let needs_input = badges
        .values()
        .filter(|badge| **badge == AgentBadge::NeedsInput)
        .count() as u32;
    host.upsert_toolbar_item(ToolbarItem {
        item_id: "needs-input-count".into(),
        label: if needs_input > 0 {
            format!("Alerts · {needs_input}")
        } else {
            "Alerts".into()
        },
        badge_count: needs_input,
        highlighted: needs_input > 0,
        action_id: "open_alerts".into(),
    })
}
