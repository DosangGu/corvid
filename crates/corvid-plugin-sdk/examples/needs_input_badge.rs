use std::collections::HashMap;

use corvid_plugin_sdk::{
    AttentionKey, AttentionReason, HostClient, HostEvent, HubEvent, HubTopic, PluginPermission,
    ToolbarItem,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (host, events) = HostClient::connect_from_env(&[
        PluginPermission::ReadAttention,
        PluginPermission::UiToolbar,
    ])?;
    let initial = host.subscribe_hub_events(&[HubTopic::Attention], true)?;

    let mut attention: HashMap<AttentionKey, (AttentionReason, bool)> = HashMap::new();
    for event in &initial {
        apply_event(&mut attention, event);
    }
    publish_count(&host, &attention)?;

    while let Some(host_event) = events.next() {
        match host_event {
            HostEvent::HubEvents(batch) => {
                for event in &batch {
                    apply_event(&mut attention, event);
                }
                publish_count(&host, &attention)?;
            }
            HostEvent::Retire => break,
            _ => {}
        }
    }
    Ok(())
}

fn apply_event(attention: &mut HashMap<AttentionKey, (AttentionReason, bool)>, event: &HubEvent) {
    match event {
        HubEvent::AttentionAdded(item) => {
            attention.insert(item.key.clone(), (item.reason, item.acknowledged));
        }
        HubEvent::AttentionRemoved { key } => {
            attention.remove(key);
        }
        _ => {}
    }
}

fn publish_count(
    host: &HostClient,
    attention: &HashMap<AttentionKey, (AttentionReason, bool)>,
) -> Result<(), corvid_plugin_sdk::SdkError> {
    let needs_input = attention
        .values()
        .filter(|(reason, acknowledged)| *reason == AttentionReason::Input && !*acknowledged)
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
