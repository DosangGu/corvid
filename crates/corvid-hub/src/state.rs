use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::extract::HostSnapshot;

pub const MAX_HOSTS: usize = 32;
pub const MAX_RUNS_PER_HOST: usize = 256;
pub const MAX_ATTENTION_PER_HOST: usize = 256;
pub const MAX_TERMINALS_PER_HOST: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnectionState {
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub host_id: Uuid,
    pub label: String,
    pub epoch: Option<Uuid>,
    pub sequence: u64,
    pub connection: HostConnectionState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HubAgentKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub agent_run_id: Uuid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HubAgentRecord {
    pub key: HubAgentKey,
    pub terminal_id: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub provider: i32,
    pub provider_id: Option<String>,
    pub badge: i32,
    pub pending_requests: u32,
    pub unverified_requests: u32,
    pub terminal_available: bool,
    pub session_title: Option<String>,
    pub program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub program_resume: Option<corvid_protocol::wire::ProgramResumeInfo>,
    pub last_observed_unix_ms: Option<u64>,
    pub response_observed_unix_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HubTerminalKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub pane_id: Uuid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HubTerminalRecord {
    pub key: HubTerminalKey,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub terminal_id: Option<Uuid>,
    pub pane_title: Option<String>,
    pub is_live: bool,
    pub program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub program_resume: Option<corvid_protocol::wire::ProgramResumeInfo>,
    pub reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    pub execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub user_vars: Vec<corvid_protocol::wire::UserVar>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HubAttentionKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub agent_run_id: Uuid,
    pub attention_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubAttentionRecord {
    pub key: HubAttentionKey,
    pub reason: i32,
    pub created_unix_ms: u64,
    pub provider: i32,
    pub provider_id: Option<String>,
    pub session_title: Option<String>,
    pub acknowledged: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HubEvent {
    HostStateChanged(HostRecord),
    AgentUpserted(HubAgentRecord),
    AgentRemoved(HubAgentKey),
    AttentionAdded(HubAttentionRecord),
    AttentionRemoved(HubAttentionKey),
    TerminalUpserted(HubTerminalRecord),
    TerminalRemoved(HubTerminalKey),
}

#[derive(Default)]
pub struct HubState {
    hosts: BTreeMap<Uuid, HostRecord>,
    agents: BTreeMap<HubAgentKey, HubAgentRecord>,
    attention: BTreeMap<HubAttentionKey, HubAttentionRecord>,
    terminals: BTreeMap<HubTerminalKey, HubTerminalRecord>,
}

impl HubState {
    pub fn upsert_host_snapshot(
        &mut self,
        host_id: Uuid,
        label: String,
        snapshot: HostSnapshot,
    ) -> Vec<HubEvent> {
        let mut events = Vec::new();
        let next_host = HostRecord {
            host_id,
            label,
            epoch: Some(snapshot.epoch),
            sequence: snapshot.sequence,
            connection: HostConnectionState::Ready,
        };
        if self.hosts.get(&host_id) != Some(&next_host) {
            if self.hosts.len() < MAX_HOSTS || self.hosts.contains_key(&host_id) {
                self.hosts.insert(host_id, next_host.clone());
                events.push(HubEvent::HostStateChanged(next_host));
            } else {
                return events;
            }
        }

        let removed_agents: Vec<HubAgentKey> = self
            .agents
            .keys()
            .filter(|key| key.host_id == host_id && !snapshot.agents.contains_key(key))
            .copied()
            .collect();
        for key in removed_agents {
            self.agents.remove(&key);
            events.push(HubEvent::AgentRemoved(key));
        }

        for (key, record) in snapshot.agents.into_iter().take(MAX_RUNS_PER_HOST) {
            if self.agents.get(&key) != Some(&record) {
                self.agents.insert(key, record.clone());
                events.push(HubEvent::AgentUpserted(record));
            }
        }

        let removed_attention: Vec<HubAttentionKey> = self
            .attention
            .keys()
            .filter(|key| key.host_id == host_id && !snapshot.attention.contains_key(key))
            .cloned()
            .collect();
        for key in removed_attention {
            self.attention.remove(&key);
            events.push(HubEvent::AttentionRemoved(key));
        }

        for (key, record) in snapshot.attention.into_iter().take(MAX_ATTENTION_PER_HOST) {
            if self.attention.get(&key) != Some(&record) {
                self.attention.insert(key, record.clone());
                events.push(HubEvent::AttentionAdded(record));
            }
        }

        let removed_terminals: Vec<HubTerminalKey> = self
            .terminals
            .keys()
            .filter(|key| key.host_id == host_id && !snapshot.terminals.contains_key(key))
            .copied()
            .collect();
        for key in removed_terminals {
            self.terminals.remove(&key);
            events.push(HubEvent::TerminalRemoved(key));
        }

        for (key, record) in snapshot.terminals.into_iter().take(MAX_TERMINALS_PER_HOST) {
            if self.terminals.get(&key) != Some(&record) {
                self.terminals.insert(key, record.clone());
                events.push(HubEvent::TerminalUpserted(record));
            }
        }

        events
    }

    pub fn set_host_connection(
        &mut self,
        host_id: Uuid,
        label: String,
        state: HostConnectionState,
    ) -> Vec<HubEvent> {
        let mut events = Vec::new();
        let next_host = match self.hosts.get(&host_id) {
            Some(existing) => HostRecord {
                host_id,
                label,
                epoch: existing.epoch,
                sequence: existing.sequence,
                connection: state,
            },
            None => HostRecord {
                host_id,
                label,
                epoch: None,
                sequence: 0,
                connection: state,
            },
        };
        if self.hosts.get(&host_id) != Some(&next_host)
            && (self.hosts.len() < MAX_HOSTS || self.hosts.contains_key(&host_id))
        {
            self.hosts.insert(host_id, next_host.clone());
            events.push(HubEvent::HostStateChanged(next_host));
        }
        events
    }

    pub fn remove_host(&mut self, host_id: Uuid) -> Vec<HubEvent> {
        let mut events = Vec::new();
        if let Some(mut record) = self.hosts.remove(&host_id) {
            record.connection = HostConnectionState::Offline;
            events.push(HubEvent::HostStateChanged(record));
        }
        let removed_agents: Vec<HubAgentKey> = self
            .agents
            .keys()
            .filter(|key| key.host_id == host_id)
            .copied()
            .collect();
        for key in removed_agents {
            self.agents.remove(&key);
            events.push(HubEvent::AgentRemoved(key));
        }
        let removed_attention: Vec<HubAttentionKey> = self
            .attention
            .keys()
            .filter(|key| key.host_id == host_id)
            .cloned()
            .collect();
        for key in removed_attention {
            self.attention.remove(&key);
            events.push(HubEvent::AttentionRemoved(key));
        }
        let removed_terminals: Vec<HubTerminalKey> = self
            .terminals
            .keys()
            .filter(|key| key.host_id == host_id)
            .copied()
            .collect();
        for key in removed_terminals {
            self.terminals.remove(&key);
            events.push(HubEvent::TerminalRemoved(key));
        }
        events
    }

    pub fn hosts(&self) -> Vec<HostRecord> {
        self.hosts.values().cloned().collect()
    }

    pub fn agents(&self, host_filter: Option<Uuid>) -> Vec<HubAgentRecord> {
        self.agents
            .values()
            .filter(|record| host_filter.is_none_or(|host| record.key.host_id == host))
            .cloned()
            .collect()
    }

    pub fn attention(&self, host_filter: Option<Uuid>) -> Vec<HubAttentionRecord> {
        self.attention
            .values()
            .filter(|record| host_filter.is_none_or(|host| record.key.host_id == host))
            .cloned()
            .collect()
    }

    pub fn terminals(&self, host_filter: Option<Uuid>) -> Vec<HubTerminalRecord> {
        self.terminals
            .values()
            .filter(|record| host_filter.is_none_or(|host| record.key.host_id == host))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_record(
        host_id: Uuid,
        epoch: Uuid,
        agent_run_id: Uuid,
        provider_id: Option<&str>,
        badge: i32,
    ) -> HubAgentRecord {
        HubAgentRecord {
            key: HubAgentKey {
                host_id,
                epoch,
                agent_run_id,
            },
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider: 4,
            provider_id: provider_id.map(str::to_owned),
            badge,
            pending_requests: 0,
            unverified_requests: 0,
            terminal_available: true,
            session_title: Some("demo".to_owned()),
            program_status: None,
            program_resume: None,
            last_observed_unix_ms: Some(100),
            response_observed_unix_ms: None,
        }
    }

    fn attention_record(
        host_id: Uuid,
        epoch: Uuid,
        agent_run_id: Uuid,
        attention_id: &str,
    ) -> HubAttentionRecord {
        HubAttentionRecord {
            key: HubAttentionKey {
                host_id,
                epoch,
                agent_run_id,
                attention_id: attention_id.to_owned(),
            },
            reason: 1,
            created_unix_ms: 200,
            provider: 4,
            provider_id: Some("aider".to_owned()),
            session_title: Some("demo".to_owned()),
            acknowledged: false,
        }
    }

    #[test]
    fn multi_host_diffing_is_idempotent_and_handles_epoch_and_attention_changes() {
        let mut hub = HubState::default();
        let host_a = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let epoch_a1 = Uuid::new_v4();
        let epoch_b1 = Uuid::new_v4();
        let run_a = Uuid::new_v4();
        let run_b = Uuid::new_v4();

        let a_rec = agent_record(host_a, epoch_a1, run_a, Some("aider"), 4);
        let a_att = attention_record(host_a, epoch_a1, run_a, "att-1");
        let events = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a1,
                sequence: 10,
                agents: BTreeMap::from([(a_rec.key, a_rec.clone())]),
                attention: BTreeMap::from([(a_att.key.clone(), a_att.clone())]),
                terminals: BTreeMap::new(),
            },
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], HubEvent::HostStateChanged(_)));
        assert!(matches!(events[1], HubEvent::AgentUpserted(_)));
        assert!(matches!(events[2], HubEvent::AttentionAdded(_)));

        // Re-ingesting identical snapshot emits no events.
        let empty = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a1,
                sequence: 10,
                agents: BTreeMap::from([(a_rec.key, a_rec.clone())]),
                attention: BTreeMap::from([(a_att.key.clone(), a_att.clone())]),
                terminals: BTreeMap::new(),
            },
        );
        assert!(empty.is_empty());

        // Host B ingest + host filter query.
        let b_rec = agent_record(host_b, epoch_b1, run_b, Some("claude"), 5);
        hub.upsert_host_snapshot(
            host_b,
            "beta".to_owned(),
            HostSnapshot {
                epoch: epoch_b1,
                sequence: 3,
                agents: BTreeMap::from([(b_rec.key, b_rec.clone())]),
                attention: BTreeMap::new(),
                terminals: BTreeMap::new(),
            },
        );
        assert_eq!(hub.hosts().len(), 2);
        assert_eq!(hub.agents(None).len(), 2);
        assert_eq!(hub.agents(Some(host_a)), vec![a_rec.clone()]);
        assert_eq!(hub.agents(Some(host_b)), vec![b_rec.clone()]);

        // Epoch rotation on host A removes old agent & attention and inserts new ones.
        let epoch_a2 = Uuid::new_v4();
        let a_rec_v2 = agent_record(host_a, epoch_a2, run_a, Some("aider"), 6);
        let events = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a2,
                sequence: 1,
                agents: BTreeMap::from([(a_rec_v2.key, a_rec_v2.clone())]),
                attention: BTreeMap::new(),
                terminals: BTreeMap::new(),
            },
        );
        assert!(events.contains(&HubEvent::AgentRemoved(a_rec.key)));
        assert!(events.contains(&HubEvent::AgentUpserted(a_rec_v2)));
        assert!(events.contains(&HubEvent::AttentionRemoved(a_att.key)));

        // Removing a host emits HostStateChanged(Offline) as well as removing its agents/attention.
        let remove_events = hub.remove_host(host_b);
        assert!(remove_events.iter().any(|ev| matches!(
            ev,
            HubEvent::HostStateChanged(rec)
                if rec.host_id == host_b && rec.connection == HostConnectionState::Offline
        )));
        assert!(remove_events.contains(&HubEvent::AgentRemoved(b_rec.key)));
    }
}
