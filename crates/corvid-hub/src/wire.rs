use anyhow::{Context, Result};
use corvid_protocol::wire::hub_event_item::Event as WireEvent;
use corvid_protocol::wire::{
    HubAgentKey as WireAgentKey, HubAgentRecord as WireAgentRecord,
    HubAttentionKey as WireAttentionKey, HubAttentionRecord as WireAttentionRecord,
    HubConnectionState as WireConnectionState, HubEventItem, HubHostRecord as WireHostRecord,
    HubTerminalKey as WireTerminalKey, HubTerminalRecord as WireTerminalRecord,
};
use uuid::Uuid;

use crate::state::{
    HostConnectionState, HostRecord, HubAgentKey, HubAgentRecord, HubAttentionKey,
    HubAttentionRecord, HubEvent, HubTerminalKey, HubTerminalRecord,
};

pub fn connection_to_wire(state: HostConnectionState) -> i32 {
    match state {
        HostConnectionState::Connecting => WireConnectionState::Connecting as i32,
        HostConnectionState::Ready => WireConnectionState::Ready as i32,
        HostConnectionState::Offline => WireConnectionState::Offline as i32,
        HostConnectionState::Incompatible => WireConnectionState::Incompatible as i32,
    }
}

pub fn connection_from_wire(raw: i32) -> Result<HostConnectionState> {
    match WireConnectionState::try_from(raw).context("unknown HubConnectionState")? {
        WireConnectionState::Connecting => Ok(HostConnectionState::Connecting),
        WireConnectionState::Ready => Ok(HostConnectionState::Ready),
        WireConnectionState::Offline => Ok(HostConnectionState::Offline),
        WireConnectionState::Incompatible => Ok(HostConnectionState::Incompatible),
        WireConnectionState::Unspecified => anyhow::bail!("unspecified HubConnectionState"),
    }
}

pub fn host_to_wire(host: &HostRecord) -> WireHostRecord {
    WireHostRecord {
        host_id: host.host_id.to_string(),
        label: host.label.clone(),
        epoch: host.epoch.map(|id| id.to_string()),
        sequence: host.sequence,
        connection: connection_to_wire(host.connection),
    }
}

pub fn host_from_wire(host: &WireHostRecord) -> Result<HostRecord> {
    Ok(HostRecord {
        host_id: Uuid::parse_str(&host.host_id)?,
        label: host.label.clone(),
        epoch: host.epoch.as_deref().map(Uuid::parse_str).transpose()?,
        sequence: host.sequence,
        connection: connection_from_wire(host.connection)?,
    })
}

pub fn agent_key_to_wire(key: HubAgentKey) -> WireAgentKey {
    WireAgentKey {
        host_id: key.host_id.to_string(),
        epoch: key.epoch.to_string(),
        agent_run_id: key.agent_run_id.to_string(),
    }
}

pub fn agent_key_from_wire(key: &WireAgentKey) -> Result<HubAgentKey> {
    Ok(HubAgentKey {
        host_id: Uuid::parse_str(&key.host_id)?,
        epoch: Uuid::parse_str(&key.epoch)?,
        agent_run_id: Uuid::parse_str(&key.agent_run_id)?,
    })
}

pub fn agent_to_wire(agent: &HubAgentRecord) -> WireAgentRecord {
    WireAgentRecord {
        key: Some(agent_key_to_wire(agent.key)),
        terminal_id: agent.terminal_id.to_string(),
        workspace_id: agent.workspace_id.to_string(),
        tab_id: agent.tab_id.to_string(),
        pane_id: agent.pane_id.to_string(),
        provider: agent.provider,
        provider_id: agent.provider_id.clone(),
        badge: agent.badge,
        pending_requests: agent.pending_requests,
        unverified_requests: agent.unverified_requests,
        terminal_available: agent.terminal_available,
        session_title: agent.session_title.clone(),
        program_status: agent.program_status.clone(),
        program_resume: agent.program_resume.clone(),
        last_observed_unix_ms: agent.last_observed_unix_ms,
        response_observed_unix_ms: agent.response_observed_unix_ms,
    }
}

pub fn agent_from_wire(agent: &WireAgentRecord) -> Result<HubAgentRecord> {
    let key = agent_key_from_wire(agent.key.as_ref().context("missing HubAgentKey")?)?;
    Ok(HubAgentRecord {
        key,
        terminal_id: Uuid::parse_str(&agent.terminal_id)?,
        workspace_id: Uuid::parse_str(&agent.workspace_id)?,
        tab_id: Uuid::parse_str(&agent.tab_id)?,
        pane_id: Uuid::parse_str(&agent.pane_id)?,
        provider: agent.provider,
        provider_id: agent.provider_id.clone(),
        badge: agent.badge,
        pending_requests: agent.pending_requests,
        unverified_requests: agent.unverified_requests,
        terminal_available: agent.terminal_available,
        session_title: agent.session_title.clone(),
        program_status: agent.program_status.clone(),
        program_resume: agent.program_resume.clone(),
        last_observed_unix_ms: agent.last_observed_unix_ms,
        response_observed_unix_ms: agent.response_observed_unix_ms,
    })
}

pub fn terminal_key_to_wire(key: HubTerminalKey) -> WireTerminalKey {
    WireTerminalKey {
        host_id: key.host_id.to_string(),
        epoch: key.epoch.to_string(),
        pane_id: key.pane_id.to_string(),
    }
}

pub fn terminal_key_from_wire(key: &WireTerminalKey) -> Result<HubTerminalKey> {
    Ok(HubTerminalKey {
        host_id: Uuid::parse_str(&key.host_id)?,
        epoch: Uuid::parse_str(&key.epoch)?,
        pane_id: Uuid::parse_str(&key.pane_id)?,
    })
}

pub fn terminal_to_wire(record: &HubTerminalRecord) -> WireTerminalRecord {
    WireTerminalRecord {
        key: Some(terminal_key_to_wire(record.key)),
        workspace_id: record.workspace_id.to_string(),
        tab_id: record.tab_id.to_string(),
        terminal_id: record.terminal_id.map(|id| id.to_string()),
        pane_title: record.pane_title.clone(),
        is_live: record.is_live,
        program_status: record.program_status.clone(),
        program_resume: record.program_resume.clone(),
        reported_directory: record.reported_directory.clone(),
        execution_context: record.execution_context.clone(),
        user_vars: record.user_vars.clone(),
    }
}

pub fn terminal_from_wire(record: &WireTerminalRecord) -> Result<HubTerminalRecord> {
    let key = terminal_key_from_wire(record.key.as_ref().context("missing HubTerminalKey")?)?;
    Ok(HubTerminalRecord {
        key,
        workspace_id: Uuid::parse_str(&record.workspace_id)?,
        tab_id: Uuid::parse_str(&record.tab_id)?,
        terminal_id: record
            .terminal_id
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()?,
        pane_title: record.pane_title.clone(),
        is_live: record.is_live,
        program_status: record.program_status.clone(),
        program_resume: record.program_resume.clone(),
        reported_directory: record.reported_directory.clone(),
        execution_context: record.execution_context.clone(),
        user_vars: record.user_vars.clone(),
    })
}

pub fn attention_key_to_wire(key: &HubAttentionKey) -> WireAttentionKey {
    WireAttentionKey {
        host_id: key.host_id.to_string(),
        epoch: key.epoch.to_string(),
        agent_run_id: key.agent_run_id.to_string(),
        attention_id: key.attention_id.clone(),
    }
}

pub fn attention_key_from_wire(key: &WireAttentionKey) -> Result<HubAttentionKey> {
    Ok(HubAttentionKey {
        host_id: Uuid::parse_str(&key.host_id)?,
        epoch: Uuid::parse_str(&key.epoch)?,
        agent_run_id: Uuid::parse_str(&key.agent_run_id)?,
        attention_id: key.attention_id.clone(),
    })
}

pub fn attention_to_wire(record: &HubAttentionRecord) -> WireAttentionRecord {
    WireAttentionRecord {
        key: Some(attention_key_to_wire(&record.key)),
        reason: record.reason,
        created_unix_ms: record.created_unix_ms,
        provider: record.provider,
        provider_id: record.provider_id.clone(),
        session_title: record.session_title.clone(),
        acknowledged: record.acknowledged,
    }
}

pub fn attention_from_wire(record: &WireAttentionRecord) -> Result<HubAttentionRecord> {
    let key = attention_key_from_wire(record.key.as_ref().context("missing HubAttentionKey")?)?;
    Ok(HubAttentionRecord {
        key,
        reason: record.reason,
        created_unix_ms: record.created_unix_ms,
        provider: record.provider,
        provider_id: record.provider_id.clone(),
        session_title: record.session_title.clone(),
        acknowledged: record.acknowledged,
    })
}

pub fn event_to_wire(event: &HubEvent) -> HubEventItem {
    let inner = match event {
        HubEvent::HostStateChanged(host) => WireEvent::HostStateChanged(host_to_wire(host)),
        HubEvent::AgentUpserted(agent) => WireEvent::AgentUpserted(agent_to_wire(agent)),
        HubEvent::AgentRemoved(key) => WireEvent::AgentRemoved(agent_key_to_wire(*key)),
        HubEvent::AttentionAdded(att) => WireEvent::AttentionAdded(attention_to_wire(att)),
        HubEvent::AttentionRemoved(key) => WireEvent::AttentionRemoved(attention_key_to_wire(key)),
        HubEvent::TerminalUpserted(term) => WireEvent::TerminalUpserted(terminal_to_wire(term)),
        HubEvent::TerminalRemoved(key) => WireEvent::TerminalRemoved(terminal_key_to_wire(*key)),
    };
    HubEventItem { event: Some(inner) }
}

pub fn event_from_wire(item: &HubEventItem) -> Result<HubEvent> {
    match item.event.as_ref().context("missing HubEventItem body")? {
        WireEvent::HostStateChanged(host) => Ok(HubEvent::HostStateChanged(host_from_wire(host)?)),
        WireEvent::AgentUpserted(agent) => Ok(HubEvent::AgentUpserted(agent_from_wire(agent)?)),
        WireEvent::AgentRemoved(key) => Ok(HubEvent::AgentRemoved(agent_key_from_wire(key)?)),
        WireEvent::AttentionAdded(att) => Ok(HubEvent::AttentionAdded(attention_from_wire(att)?)),
        WireEvent::AttentionRemoved(key) => {
            Ok(HubEvent::AttentionRemoved(attention_key_from_wire(key)?))
        }
        WireEvent::TerminalUpserted(term) => {
            Ok(HubEvent::TerminalUpserted(terminal_from_wire(term)?))
        }
        WireEvent::TerminalRemoved(key) => {
            Ok(HubEvent::TerminalRemoved(terminal_key_from_wire(key)?))
        }
    }
}

pub const HUB_BODY_BUDGET: usize = corvid_protocol::CONTROL_LIMIT - 4096;

pub fn budget_agent_list(agents: Vec<WireAgentRecord>, max_items: usize) -> Vec<WireAgentRecord> {
    use prost::Message as _;

    let mut out = Vec::new();
    let mut bytes = 16usize;
    for agent in agents.into_iter().take(max_items) {
        let item_bytes = agent.encoded_len() + 4;
        if !out.is_empty() && bytes.saturating_add(item_bytes) > HUB_BODY_BUDGET {
            break;
        }
        bytes = bytes.saturating_add(item_bytes);
        out.push(agent);
    }
    out
}

pub fn budget_attention_list(
    items: Vec<WireAttentionRecord>,
    max_items: usize,
) -> Vec<WireAttentionRecord> {
    use prost::Message as _;

    let mut out = Vec::new();
    let mut bytes = 16usize;
    for item in items.into_iter().take(max_items) {
        let item_bytes = item.encoded_len() + 4;
        if !out.is_empty() && bytes.saturating_add(item_bytes) > HUB_BODY_BUDGET {
            break;
        }
        bytes = bytes.saturating_add(item_bytes);
        out.push(item);
    }
    out
}

pub fn budget_terminal_list(
    items: Vec<WireTerminalRecord>,
    max_items: usize,
) -> Vec<WireTerminalRecord> {
    use prost::Message as _;

    let mut out = Vec::new();
    let mut bytes = 16usize;
    for item in items.into_iter().take(max_items) {
        let item_bytes = item.encoded_len() + 4;
        if !out.is_empty() && bytes.saturating_add(item_bytes) > HUB_BODY_BUDGET {
            break;
        }
        bytes = bytes.saturating_add(item_bytes);
        out.push(item);
    }
    out
}

pub fn chunk_hub_event_batches(
    events: &[HubEvent],
    max_per_batch: usize,
) -> Vec<corvid_protocol::wire::HubEventBatch> {
    use prost::Message as _;

    if events.is_empty() {
        return Vec::new();
    }
    let limit = max_per_batch.max(1);
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut bytes = 16usize;
    for event in events {
        let wire_item = event_to_wire(event);
        let item_bytes = wire_item.encoded_len() + 4;
        if !current.is_empty()
            && (current.len() >= limit || bytes.saturating_add(item_bytes) > HUB_BODY_BUDGET)
        {
            batches.push(corvid_protocol::wire::HubEventBatch {
                events: std::mem::take(&mut current),
            });
            bytes = 16;
        }
        bytes = bytes.saturating_add(item_bytes);
        current.push(wire_item);
    }
    if !current.is_empty() {
        batches.push(corvid_protocol::wire::HubEventBatch { events: current });
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_and_chunk_helpers_stay_below_control_limit() {
        use prost::Message as _;

        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let long_title = "x".repeat(4096);
        let mut events = Vec::new();
        let mut agents = Vec::new();
        for _ in 0..100 {
            let rec = HubAgentRecord {
                key: HubAgentKey {
                    host_id,
                    epoch,
                    agent_run_id: Uuid::new_v4(),
                },
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                pane_id: Uuid::new_v4(),
                terminal_id: Uuid::new_v4(),
                provider: 1,
                provider_id: Some("claude".into()),
                badge: 0,
                pending_requests: 0,
                unverified_requests: 0,
                terminal_available: true,
                session_title: Some(long_title.clone()),
                program_status: None,
                program_resume: None,
                last_observed_unix_ms: Some(1),
                response_observed_unix_ms: None,
            };
            agents.push(agent_to_wire(&rec));
            events.push(HubEvent::AgentUpserted(rec));
        }

        let budgeted = budget_agent_list(agents, 1024);
        assert!(!budgeted.is_empty());
        assert!(budgeted.len() < 100);
        let list_msg = corvid_protocol::wire::HubAgentList { agents: budgeted };
        assert!(list_msg.encoded_len() < corvid_protocol::CONTROL_LIMIT);

        let batches = chunk_hub_event_batches(&events, 256);
        assert!(batches.len() > 1);
        for batch in batches {
            assert!(batch.encoded_len() < corvid_protocol::CONTROL_LIMIT);
        }
    }
}
