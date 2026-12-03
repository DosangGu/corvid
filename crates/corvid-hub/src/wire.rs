use anyhow::{Context, Result};
use corvid_protocol::wire::hub_event_item::Event as WireEvent;
use corvid_protocol::wire::{
    HubAgentKey as WireAgentKey, HubAgentRecord as WireAgentRecord,
    HubAttentionKey as WireAttentionKey, HubAttentionRecord as WireAttentionRecord,
    HubConnectionState as WireConnectionState, HubEventItem, HubHostRecord as WireHostRecord,
};
use uuid::Uuid;

use crate::state::{
    HostConnectionState, HostRecord, HubAgentKey, HubAgentRecord, HubAttentionKey,
    HubAttentionRecord, HubEvent,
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
        last_observed_unix_ms: agent.last_observed_unix_ms,
        response_observed_unix_ms: agent.response_observed_unix_ms,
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
    }
}
