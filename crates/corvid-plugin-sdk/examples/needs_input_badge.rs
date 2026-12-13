use std::collections::HashMap;

use corvid_plugin_sdk::{
    AgentBadge, HostClient, HostEvent, HubEvent, HubTopic, PluginPermission, ToolbarItem,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (host, events) =
        HostClient::connect_from_env(&[PluginPermission::ReadAgents, PluginPermission::UiToolbar])?;
    let initial = host.subscribe_hub_events(&[HubTopic::Agents], true)?;

    let mut badges: HashMap<corvid_plugin_sdk::AgentKey, AgentBadge> = HashMap::new();
    for event in &initial {
        apply_event(&mut badges, event);
    }
    publish_count(&host, &badges)?;

    while let Some(host_event) = events.next() {
        match host_event {
            HostEvent::HubEvents(batch) => {
                for event in &batch {
                    apply_event(&mut badges, event);
                }
                publish_count(&host, &badges)?;
            }
            HostEvent::Retire => break,
            _ => {}
        }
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
