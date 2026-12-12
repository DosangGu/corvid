use std::collections::BTreeMap;

use corvid_hub::{
    HostConnectionState, HostRecord, HubAgentKey, HubAgentRecord, HubAttentionKey,
    HubAttentionRecord, HubEvent,
};
use corvid_protocol::wire::{
    AgentCollection, EvidenceConfidence, PresentedAttention, PresentedRun, PresentedRunKey,
    PromptObservation, RunAvailability,
};
use uuid::Uuid;

#[derive(Default)]
pub struct HubDeckProjection {
    hosts: BTreeMap<Uuid, HostRecord>,
    agents: BTreeMap<HubAgentKey, HubAgentRecord>,
    attention: BTreeMap<HubAttentionKey, HubAttentionRecord>,
    pinned: Vec<HubAgentKey>,
}

impl HubDeckProjection {
    pub fn apply_events(&mut self, events: &[HubEvent]) {
        for event in events {
            match event {
                HubEvent::HostStateChanged(host) => {
                    self.hosts.insert(host.host_id, host.clone());
                }
                HubEvent::AgentUpserted(agent) => {
                    self.agents.insert(agent.key, agent.clone());
                }
                HubEvent::AgentRemoved(key) => {
                    self.agents.remove(key);
                    self.pinned.retain(|pinned| pinned != key);
                }
                HubEvent::AttentionAdded(att) => {
                    self.attention.insert(att.key.clone(), att.clone());
                }
                HubEvent::AttentionRemoved(key) => {
                    self.attention.remove(key);
                }
                HubEvent::TerminalUpserted(_) | HubEvent::TerminalRemoved(_) => {}
            }
        }
    }

    pub fn pin(&mut self, key: HubAgentKey) {
        if !self.pinned.contains(&key) {
            self.pinned.push(key);
        }
    }

    pub fn unpin(&mut self, key: HubAgentKey) {
        self.pinned.retain(|existing| *existing != key);
    }

    pub fn hosts(&self) -> impl Iterator<Item = &HostRecord> {
        self.hosts.values()
    }

    pub fn presented_runs(&self) -> Vec<PresentedRun> {
        let mut items: Vec<(bool, u32, u64, PresentedRun)> = self
            .agents
            .values()
            .map(|agent| {
                let availability = self
                    .hosts
                    .get(&agent.key.host_id)
                    .map(|host| match host.connection {
                        HostConnectionState::Ready => {
                            if agent.terminal_available {
                                RunAvailability::Available
                            } else {
                                RunAvailability::Historical
                            }
                        }
                        HostConnectionState::Connecting | HostConnectionState::Offline => {
                            RunAvailability::Offline
                        }
                        HostConnectionState::Incompatible => RunAvailability::CheckNeeded,
                    })
                    .unwrap_or(RunAvailability::CheckNeeded);

                let mut unseen_attention = 0_u32;
                let mut latest_alert: Option<(u64, &str)> = None;
                for att in self.attention.values() {
                    if !att.acknowledged
                        && att.key.host_id == agent.key.host_id
                        && att.key.epoch == agent.key.epoch
                        && att.key.agent_run_id == agent.key.agent_run_id
                    {
                        unseen_attention = unseen_attention.saturating_add(1);
                        let candidate = (att.created_unix_ms, att.key.attention_id.as_str());
                        if latest_alert.is_none_or(|current| candidate > current) {
                            latest_alert = Some(candidate);
                        }
                    }
                }

                let pinned = self.pinned.contains(&agent.key);
                let urgent = agent.pending_requests.saturating_add(unseen_attention);
                let recency = agent.last_observed_unix_ms.unwrap_or(0);
                let run = PresentedRun {
                    key: Some(to_wire_run_key(agent.key)),
                    availability: availability as i32,
                    last_badge: agent.badge,
                    provider: agent.provider,
                    provider_id: agent.provider_id.clone(),
                    confidence: EvidenceConfidence::Confirmed as i32,
                    collection: AgentCollection::Healthy as i32,
                    pending_requests: agent.pending_requests,
                    unverified_requests: agent.unverified_requests,
                    unseen_attention,
                    latest_unseen_attention_id: latest_alert.map(|(_, id)| id.to_owned()),
                    last_response_unix_ms: agent.response_observed_unix_ms,
                    last_observed_unix_ms: agent.last_observed_unix_ms,
                    prompt_observation: PromptObservation::Unspecified as i32,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: None,
                    session_title: agent.session_title.clone(),
                    prompt_observed_unix_ms: None,
                    program_status: agent.program_status.clone(),
                };
                (pinned, urgent, recency, run)
            })
            .collect();

        items.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| (b.1 > 0).cmp(&(a.1 > 0)))
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });

        items.into_iter().map(|(_, _, _, run)| run).collect()
    }

    pub fn presented_attention(&self) -> Vec<PresentedAttention> {
        let mut items: Vec<&HubAttentionRecord> = self
            .attention
            .values()
            .filter(|att| !att.acknowledged)
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.created_unix_ms));
        items
            .into_iter()
            .map(|att| PresentedAttention {
                run: Some(to_wire_run_key(HubAgentKey {
                    host_id: att.key.host_id,
                    epoch: att.key.epoch,
                    agent_run_id: att.key.agent_run_id,
                })),
                attention_id: att.key.attention_id.clone(),
                reason: att.reason,
                created_unix_ms: att.created_unix_ms,
                provider: att.provider,
                provider_id: att.provider_id.clone(),
                request_status: None,
                request_kind: None,
                session_title: att.session_title.clone(),
            })
            .collect()
    }
}

fn to_wire_run_key(key: HubAgentKey) -> PresentedRunKey {
    PresentedRunKey {
        host_id: key.host_id.to_string(),
        remote_epoch: key.epoch.to_string(),
        agent_run_id: key.agent_run_id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(
        host_id: Uuid,
        epoch: Uuid,
        run_id: Uuid,
        provider_id: &str,
        observed_ms: u64,
    ) -> HubAgentRecord {
        HubAgentRecord {
            key: HubAgentKey {
                host_id,
                epoch,
                agent_run_id: run_id,
            },
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider: 4,
            provider_id: Some(provider_id.to_owned()),
            badge: 4,
            pending_requests: 0,
            unverified_requests: 0,
            terminal_available: true,
            session_title: Some(format!("{provider_id}-session")),
            program_status: None,
            program_resume: None,
            last_observed_unix_ms: Some(observed_ms),
            response_observed_unix_ms: None,
        }
    }

    #[test]
    fn projects_multi_host_events_preserves_provider_id_and_orders_pins() {
        let mut projection = HubDeckProjection::default();
        let host_a = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let run_a = Uuid::new_v4();
        let run_b = Uuid::new_v4();

        let rec_a = agent(host_a, epoch_a, run_a, "aider", 100);
        let rec_b = agent(host_b, epoch_b, run_b, "goose", 200);
        let att_key = HubAttentionKey {
            host_id: host_a,
            epoch: epoch_a,
            agent_run_id: run_a,
            attention_id: "att-1".to_owned(),
        };
        let att_a = HubAttentionRecord {
            key: att_key.clone(),
            reason: 1,
            created_unix_ms: 150,
            provider: 4,
            provider_id: Some("aider".to_owned()),
            session_title: Some("aider-session".to_owned()),
            acknowledged: false,
        };

        projection.apply_events(&[
            HubEvent::HostStateChanged(HostRecord {
                host_id: host_a,
                label: "alpha".to_owned(),
                epoch: Some(epoch_a),
                sequence: 1,
                connection: HostConnectionState::Ready,
            }),
            HubEvent::HostStateChanged(HostRecord {
                host_id: host_b,
                label: "beta".to_owned(),
                epoch: Some(epoch_b),
                sequence: 1,
                connection: HostConnectionState::Ready,
            }),
            HubEvent::AgentUpserted(rec_a.clone()),
            HubEvent::AgentUpserted(rec_b.clone()),
            HubEvent::AttentionAdded(att_a),
        ]);

        // Pin run_b; run_b comes first despite run_a having attention.
        projection.pin(rec_b.key);
        let runs = projection.presented_runs();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].provider_id.as_deref(), Some("goose"));
        assert_eq!(runs[1].provider_id.as_deref(), Some("aider"));
        assert_eq!(runs[1].unseen_attention, 1);
        assert_eq!(runs[1].latest_unseen_attention_id.as_deref(), Some("att-1"));

        let attention = projection.presented_attention();
        assert_eq!(attention.len(), 1);
        assert_eq!(attention[0].provider_id.as_deref(), Some("aider"));

        // Removal cleans up both agents and attention.
        projection.apply_events(&[
            HubEvent::AttentionRemoved(att_key),
            HubEvent::AgentRemoved(rec_a.key),
        ]);
        assert_eq!(projection.presented_runs().len(), 1);
        assert!(projection.presented_attention().is_empty());
    }
}
