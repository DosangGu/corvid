use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use corvid_agent_deck_ui::deck_core::model::{
    ConnectionState, DeckAttention, DeckAttentionItem, DeckRun, DeckRunKey, DeckSlot, DeckSlots,
    Link, MAX_SLOTS, PRESENTATION_PAGE_SIZE, RunAvailability, Snapshot,
};
use corvid_ai_agents::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, NormalizedAttention, NormalizedAvailability,
};
use corvid_plugin_sdk::{AttentionReason, HostConnection, HostInfo};
use corvid_protocol::wire::AttentionReason as WireAttentionReason;
use uuid::Uuid;

use crate::runtime::catalog::Host;

pub(crate) struct SdkProjection {
    pub hosts: BTreeMap<Uuid, Arc<Host>>,
    pub host_labels: BTreeMap<Uuid, String>,
    pub attentions: Vec<(Uuid, DeckAttention)>,
    pub pane_ids: HashMap<AgentKey, Uuid>,
}

pub(crate) fn project_agent_snapshot(
    snapshot: &AgentSnapshot,
    sdk_link: Uuid,
    sdk_controller: Uuid,
    sdk_generation: Uuid,
) -> SdkProjection {
    let mut hosts = BTreeMap::new();
    let mut host_labels = BTreeMap::new();
    let mut attentions = Vec::new();
    let mut pane_ids = HashMap::new();

    for agent in &snapshot.agents {
        pane_ids.insert(agent.key, agent.pane_id);
    }

    for host in &snapshot.hosts {
        let (link, pages) = project_host(
            host,
            &snapshot.agents,
            sdk_link,
            sdk_controller,
            sdk_generation,
        );
        host_labels.insert(host.host_id, host.label.clone());
        hosts.insert(
            host.host_id,
            Arc::new(Host {
                label: host.label.clone(),
                link,
                pages,
            }),
        );
        attentions.push((
            host.host_id,
            project_host_attention(host, &snapshot.attention, sdk_controller, sdk_generation),
        ));
    }

    SdkProjection {
        hosts,
        host_labels,
        attentions,
        pane_ids,
    }
}

fn to_connection_state(connection: HostConnection) -> ConnectionState {
    match connection {
        HostConnection::Connecting => ConnectionState::Connecting,
        HostConnection::Ready => ConnectionState::Ready,
        HostConnection::Offline => ConnectionState::Offline,
        HostConnection::Incompatible => ConnectionState::Incompatible,
    }
}

fn project_host(
    host: &HostInfo,
    agents: &[corvid_ai_agents::intelligence::NormalizedAgent],
    sdk_link: Uuid,
    sdk_controller: Uuid,
    sdk_generation: Uuid,
) -> (Link, Vec<Arc<Snapshot>>) {
    let link = match host.connection {
        HostConnection::Connecting => Link::Connecting,
        HostConnection::Ready => Link::Online,
        HostConnection::Offline => Link::Unavailable,
        HostConnection::Incompatible => Link::Incompatible,
    };
    let connection = to_connection_state(host.connection);
    let is_ready = host.connection == HostConnection::Ready && host.epoch.is_some();
    let control_generation = is_ready.then(|| sdk_generation.to_string());
    let controller_id = sdk_controller.to_string();
    let remote_epoch = host.epoch.map(|e| e.to_string());
    let remote_sequence = is_ready.then_some(host.sequence);

    let host_agents: Vec<&corvid_ai_agents::intelligence::NormalizedAgent> = agents
        .iter()
        .filter(|agent| {
            agent.key.host_id == host.host_id
                && agent.availability != NormalizedAvailability::Historical
                && agent.badge != AgentBadge::Ended
        })
        .collect();
    let overflow_count = host_agents.len().saturating_sub(MAX_SLOTS as usize) as u32;

    let mut slots = Vec::with_capacity(host_agents.len().min(MAX_SLOTS as usize));
    for (idx, agent) in host_agents.iter().take(MAX_SLOTS as usize).enumerate() {
        slots.push(DeckSlot {
            slot_id: idx as u32 + 1,
            revision: 1,
            pinned: agent.pinned,
            run: Some(to_deck_run(agent)),
        });
    }
    if slots.is_empty() {
        slots.push(DeckSlot {
            slot_id: 1,
            revision: 1,
            ..Default::default()
        });
    }

    let overflow_runs: Vec<DeckRun> = host_agents
        .iter()
        .skip(MAX_SLOTS as usize)
        .map(|agent| to_deck_run(agent))
        .collect();

    let page_size = PRESENTATION_PAGE_SIZE as usize;
    let base_slots = DeckSlots {
        controller_id,
        connection,
        remote_epoch,
        remote_sequence,
        control_generation,
        slots,
        overflow: Vec::new(),
        overflow_count,
    };

    let mut pages = Vec::new();
    if overflow_runs.is_empty() {
        pages.push(Arc::new(Snapshot {
            link: sdk_link,
            host: host.host_id,
            page: 0,
            data: base_slots,
        }));
    } else {
        for (page_idx, chunk) in overflow_runs.chunks(page_size).enumerate() {
            let mut data = base_slots.clone();
            data.overflow = chunk.to_vec();
            pages.push(Arc::new(Snapshot {
                link: sdk_link,
                host: host.host_id,
                page: page_idx as u32,
                data,
            }));
        }
    }

    (link, pages)
}

fn project_host_attention(
    host: &HostInfo,
    attention: &[NormalizedAttention],
    sdk_controller: Uuid,
    sdk_generation: Uuid,
) -> DeckAttention {
    let connection = to_connection_state(host.connection);
    let is_ready = host.connection == HostConnection::Ready && host.epoch.is_some();
    let entries = attention
        .iter()
        .filter(|att| att.key.host_id == host.host_id)
        .map(|att| DeckAttentionItem {
            run: Some(DeckRunKey {
                host_id: att.key.host_id.to_string(),
                remote_epoch: att.key.epoch.to_string(),
                terminal_id: att.key.terminal_id.to_string(),
            }),
            attention_id: att.key.attention_id.clone(),
            reason: to_wire_attention_reason(att.reason),
            created_unix_ms: att.created_unix_ms,
            provider_id: Some(att.provider_id.clone()),
            session_title: att.session_title.clone(),
        })
        .collect();
    DeckAttention {
        controller_id: sdk_controller.to_string(),
        connection,
        remote_epoch: host.epoch.map(|e| e.to_string()),
        remote_sequence: is_ready.then_some(host.sequence),
        control_generation: is_ready.then(|| sdk_generation.to_string()),
        attention: entries,
        omitted_count: 0,
    }
}

fn to_deck_run(agent: &corvid_ai_agents::intelligence::NormalizedAgent) -> DeckRun {
    DeckRun {
        key: Some(DeckRunKey {
            host_id: agent.key.host_id.to_string(),
            remote_epoch: agent.key.epoch.to_string(),
            terminal_id: agent.key.terminal_id.to_string(),
        }),
        availability: match agent.availability {
            NormalizedAvailability::Available => RunAvailability::Available,
            NormalizedAvailability::Historical => RunAvailability::Historical,
            NormalizedAvailability::Offline => RunAvailability::Offline,
            NormalizedAvailability::CheckNeeded => RunAvailability::CheckNeeded,
        },
        last_badge: agent.badge,
        provider_id: Some(agent.provider_id.clone()),
        pending_requests: agent.pending_requests,
        unverified_requests: agent.unverified_requests,
        unseen_attention: agent.unseen_attention,
        latest_unseen_attention_id: agent.latest_unseen_attention_id.clone(),
        last_response_unix_ms: agent.response_observed_unix_ms,
        last_observed_unix_ms: agent.last_observed_unix_ms,
        session_title: agent.session_title.clone(),
        pending_since_unix_ms: agent.pending_since_unix_ms,
        new_result_unix_ms: matches!(
            agent.badge,
            AgentBadge::ResponseObserved | AgentBadge::Error
        )
        .then_some(agent.response_observed_unix_ms)
        .flatten(),
        ..Default::default()
    }
}

fn to_wire_attention_reason(reason: AttentionReason) -> WireAttentionReason {
    match reason {
        AttentionReason::Unknown => WireAttentionReason::Unspecified,
        AttentionReason::Input => WireAttentionReason::Input,
        AttentionReason::Response => WireAttentionReason::Response,
        AttentionReason::Failure => WireAttentionReason::Failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_ai_agents::intelligence::NormalizedAgent;

    fn sample_agent(host_id: Uuid, epoch: Uuid, id: u128, pinned: bool) -> NormalizedAgent {
        NormalizedAgent {
            key: AgentKey {
                host_id,
                epoch,
                terminal_id: Uuid::from_u128(id),
            },
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::from_u128(1000 + id),
            provider_id: if id.is_multiple_of(2) {
                "codex".into()
            } else {
                "aider".into()
            },
            provider_display_name: if id.is_multiple_of(2) {
                "Codex".into()
            } else {
                "Aider".into()
            },
            icon_hint: None,
            accent_color: None,
            availability: NormalizedAvailability::Available,
            badge: AgentBadge::NeedsInput,
            pending_requests: 1,
            unverified_requests: 0,
            unseen_attention: 1,
            latest_unseen_attention_id: Some(Uuid::from_u128(5000 + id).to_string()),
            terminal_available: true,
            session_title: Some(format!("Session {id}")),
            last_observed_unix_ms: Some(100),
            pending_since_unix_ms: Some(42),
            response_observed_unix_ms: None,
            program_resume: None,
            pinned,
            priority_score: 60.0,
        }
    }

    #[test]
    fn projects_hosts_slots_overflow_and_attention_from_agent_snapshot() {
        let host_ready = Uuid::from_u128(1);
        let epoch_ready = Uuid::from_u128(10);
        let host_offline = Uuid::from_u128(2);

        let mut agents = Vec::new();
        for i in 1..=(MAX_SLOTS as u128 + 3) {
            agents.push(sample_agent(host_ready, epoch_ready, i, i == 1));
        }

        let att_id = Uuid::new_v4().to_string();
        let snapshot = AgentSnapshot {
            hosts: vec![
                HostInfo {
                    host_id: host_ready,
                    label: "Local".into(),
                    epoch: Some(epoch_ready),
                    sequence: 7,
                    connection: HostConnection::Ready,
                },
                HostInfo {
                    host_id: host_offline,
                    label: "SSH · box".into(),
                    epoch: None,
                    sequence: 0,
                    connection: HostConnection::Offline,
                },
            ],
            agents,
            attention: vec![NormalizedAttention {
                key: corvid_plugin_sdk::AttentionKey {
                    host_id: host_ready,
                    epoch: epoch_ready,
                    terminal_id: Uuid::from_u128(1),
                    attention_id: att_id.clone(),
                },
                reason: AttentionReason::Input,
                created_unix_ms: 42,
                provider_id: "aider".into(),
                provider_display_name: "Aider".into(),
                session_title: Some("Session 1".into()),
            }],
            generated_unix_ms: 1000,
        };

        let sdk_link = Uuid::new_v4();
        let sdk_controller = Uuid::new_v4();
        let sdk_generation = Uuid::new_v4();
        let projected = project_agent_snapshot(&snapshot, sdk_link, sdk_controller, sdk_generation);

        assert_eq!(projected.hosts.len(), 2);
        let ready = &projected.hosts[&host_ready];
        assert!(matches!(ready.link, Link::Online));
        assert_eq!(ready.pages.len(), 1);
        assert_eq!(ready.pages[0].data.slots.len(), MAX_SLOTS as usize);
        assert!(ready.pages[0].data.slots[0].pinned);
        assert_eq!(ready.pages[0].data.overflow.len(), 3);
        assert_eq!(ready.pages[0].data.overflow_count, 3);
        assert!(ready.accepts(&ready.pages[0]));

        let offline = &projected.hosts[&host_offline];
        assert!(matches!(offline.link, Link::Unavailable));
        assert!(offline.pages[0].generation().is_none());

        assert_eq!(projected.pane_ids.len(), MAX_SLOTS as usize + 3);
        assert_eq!(
            projected.pane_ids[&AgentKey {
                host_id: host_ready,
                epoch: epoch_ready,
                terminal_id: Uuid::from_u128(1),
            }],
            Uuid::from_u128(1001)
        );
        let ready_att = projected
            .attentions
            .iter()
            .find(|(h, _)| *h == host_ready)
            .map(|(_, att)| att)
            .unwrap();
        assert_eq!(ready_att.attention.len(), 1);
        assert_eq!(ready_att.attention[0].attention_id, att_id);
    }

    #[test]
    fn to_deck_run_forwards_pending_since_and_scopes_new_result_by_badge() {
        let host = Uuid::from_u128(1);
        let epoch = Uuid::from_u128(2);

        let mut waiting = sample_agent(host, epoch, 1, false);
        waiting.pending_since_unix_ms = Some(1_234);
        waiting.response_observed_unix_ms = Some(999);
        let waiting_run = to_deck_run(&waiting);
        assert_eq!(waiting_run.pending_since_unix_ms, Some(1_234));
        assert_eq!(waiting_run.new_result_unix_ms, None);

        for badge in [AgentBadge::ResponseObserved, AgentBadge::Error] {
            let mut agent = sample_agent(host, epoch, 2, false);
            agent.badge = badge;
            agent.pending_requests = 0;
            agent.pending_since_unix_ms = None;
            agent.response_observed_unix_ms = Some(5_678);
            let run = to_deck_run(&agent);
            assert_eq!(run.new_result_unix_ms, Some(5_678));
            assert_eq!(run.last_response_unix_ms, Some(5_678));
        }

        for badge in [AgentBadge::Working, AgentBadge::Ready, AgentBadge::Ended] {
            let mut agent = sample_agent(host, epoch, 3, false);
            agent.badge = badge;
            agent.pending_requests = 0;
            agent.pending_since_unix_ms = None;
            agent.response_observed_unix_ms = Some(5_678);
            let run = to_deck_run(&agent);
            assert_eq!(run.new_result_unix_ms, None);
            assert_eq!(run.last_response_unix_ms, Some(5_678));
        }
    }

    #[test]
    fn excludes_historical_and_ended_agents_from_slots_and_overflow() {
        let host_mixed = Uuid::from_u128(1);
        let host_ended_only = Uuid::from_u128(2);
        let epoch = Uuid::from_u128(10);

        let mut agents = Vec::new();
        for i in 1..=(MAX_SLOTS as u128 + 2) {
            let mut live = sample_agent(host_mixed, epoch, i, false);
            live.badge = if i % 2 == 0 {
                AgentBadge::Ready
            } else {
                AgentBadge::Working
            };
            live.pending_requests = 0;
            live.pending_since_unix_ms = None;
            agents.push(live);
        }

        let mut historical = sample_agent(host_mixed, epoch, 900, false);
        historical.availability = NormalizedAvailability::Historical;
        historical.badge = AgentBadge::Ended;
        agents.push(historical);

        let mut ended_but_available = sample_agent(host_mixed, epoch, 901, false);
        ended_but_available.badge = AgentBadge::Ended;
        agents.push(ended_but_available);

        let mut host2_historical = sample_agent(host_ended_only, epoch, 902, false);
        host2_historical.availability = NormalizedAvailability::Historical;
        host2_historical.badge = AgentBadge::Ended;
        agents.push(host2_historical);

        let mut host2_ended = sample_agent(host_ended_only, epoch, 903, false);
        host2_ended.badge = AgentBadge::Ended;
        agents.push(host2_ended);

        let snapshot = AgentSnapshot {
            hosts: vec![
                HostInfo {
                    host_id: host_mixed,
                    label: "Mixed".into(),
                    epoch: Some(epoch),
                    sequence: 1,
                    connection: HostConnection::Ready,
                },
                HostInfo {
                    host_id: host_ended_only,
                    label: "EndedOnly".into(),
                    epoch: Some(epoch),
                    sequence: 1,
                    connection: HostConnection::Ready,
                },
            ],
            agents,
            attention: Vec::new(),
            generated_unix_ms: 1_000,
        };

        let projected =
            project_agent_snapshot(&snapshot, Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

        let mixed = &projected.hosts[&host_mixed];
        assert_eq!(mixed.pages.len(), 1);
        assert_eq!(mixed.pages[0].data.slots.len(), MAX_SLOTS as usize);
        assert_eq!(mixed.pages[0].data.overflow.len(), 2);
        assert_eq!(mixed.pages[0].data.overflow_count, 2);
        assert!(
            mixed.pages[0]
                .data
                .slots
                .iter()
                .filter_map(|slot| slot.run.as_ref())
                .chain(mixed.pages[0].data.overflow.iter())
                .all(|run| {
                    run.availability != RunAvailability::Historical
                        && run.last_badge != AgentBadge::Ended
                })
        );

        let ended_only = &projected.hosts[&host_ended_only];
        assert_eq!(ended_only.pages.len(), 1);
        assert_eq!(ended_only.pages[0].data.slots.len(), 1);
        assert!(ended_only.pages[0].data.slots[0].run.is_none());
        assert!(ended_only.pages[0].data.overflow.is_empty());
        assert_eq!(ended_only.pages[0].data.overflow_count, 0);
    }
}
