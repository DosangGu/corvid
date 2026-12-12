use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use corvid_ai_agents::intelligence::{AgentSnapshot, NormalizedAttention, NormalizedAvailability};
use corvid_companion::{MAX_SLOTS, PRESENTATION_PAGE_SIZE};
use corvid_plugin_sdk::{AgentBadge, AgentKey, AttentionReason, HostConnection, HostInfo};
use corvid_presentation::ipc::Link;
use corvid_presentation::model::Snapshot;
use corvid_protocol::wire::{
    AgentBadge as WireAgentBadge, AgentCollection, AgentProvider,
    AttentionReason as WireAttentionReason, CompanionConnection, EvidenceConfidence,
    LayoutRecovery, PresentationAttention, PresentationSlots, PresentedAttention, PresentedRun,
    PresentedRunKey, PresentedSlot, RunAvailability,
};
use uuid::Uuid;

use crate::runtime::catalog::Host;

pub(crate) struct SdkProjection {
    pub hosts: BTreeMap<Uuid, Arc<Host>>,
    pub host_labels: BTreeMap<Uuid, String>,
    pub attentions: Vec<(Uuid, PresentationAttention)>,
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
    let connection = match host.connection {
        HostConnection::Connecting => CompanionConnection::Connecting as i32,
        HostConnection::Ready => CompanionConnection::Ready as i32,
        HostConnection::Offline => CompanionConnection::Offline as i32,
        HostConnection::Incompatible => CompanionConnection::Incompatible as i32,
    };
    let is_ready = host.connection == HostConnection::Ready && host.epoch.is_some();
    let control_generation = is_ready.then(|| sdk_generation.to_string());
    let controller_id = sdk_controller.to_string();
    let remote_epoch = host.epoch.map(|e| e.to_string());
    let remote_sequence = is_ready.then_some(host.sequence);

    let host_agents: Vec<&corvid_ai_agents::intelligence::NormalizedAgent> = agents
        .iter()
        .filter(|agent| agent.key.host_id == host.host_id)
        .collect();
    let overflow_count = host_agents.len().saturating_sub(MAX_SLOTS as usize) as u32;

    let mut slots = Vec::with_capacity(host_agents.len().min(MAX_SLOTS as usize));
    for (idx, agent) in host_agents.iter().take(MAX_SLOTS as usize).enumerate() {
        slots.push(PresentedSlot {
            slot_id: idx as u32 + 1,
            revision: 1,
            pinned: agent.pinned,
            run: Some(to_presented_run(agent)),
        });
    }
    if slots.is_empty() {
        slots.push(PresentedSlot {
            slot_id: 1,
            revision: 1,
            ..Default::default()
        });
    }

    let overflow_runs: Vec<PresentedRun> = host_agents
        .iter()
        .skip(MAX_SLOTS as usize)
        .map(|agent| to_presented_run(agent))
        .collect();

    let page_size = PRESENTATION_PAGE_SIZE as usize;
    let base_slots = PresentationSlots {
        controller_id,
        connection,
        issue_code: None,
        remote_epoch,
        remote_sequence,
        control_generation,
        layout_recovery: LayoutRecovery::Normal as i32,
        slots,
        overflow: Vec::new(),
        recent_ended: Vec::new(),
        suppressed: Vec::new(),
        bindings: Vec::new(),
        overflow_count,
        suppressed_count: 0,
    };

    let mut pages = Vec::new();
    if overflow_runs.is_empty() {
        pages.push(Arc::new(Snapshot {
            link: sdk_link,
            host: host.host_id,
            page: 0,
            data: base_slots,
            #[cfg(windows)]
            can_pair_wezterm: false,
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
                #[cfg(windows)]
                can_pair_wezterm: false,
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
) -> PresentationAttention {
    let connection = match host.connection {
        HostConnection::Connecting => CompanionConnection::Connecting as i32,
        HostConnection::Ready => CompanionConnection::Ready as i32,
        HostConnection::Offline => CompanionConnection::Offline as i32,
        HostConnection::Incompatible => CompanionConnection::Incompatible as i32,
    };
    let is_ready = host.connection == HostConnection::Ready && host.epoch.is_some();
    let entries = attention
        .iter()
        .filter(|att| att.key.host_id == host.host_id)
        .map(|att| PresentedAttention {
            run: Some(PresentedRunKey {
                host_id: att.key.host_id.to_string(),
                remote_epoch: att.key.epoch.to_string(),
                agent_run_id: att.key.agent_run_id.to_string(),
            }),
            attention_id: att.key.attention_id.clone(),
            reason: to_wire_attention_reason(att.reason) as i32,
            created_unix_ms: att.created_unix_ms,
            provider: to_wire_provider(&att.provider_id) as i32,
            provider_id: Some(att.provider_id.clone()),
            request_status: None,
            request_kind: None,
            session_title: att.session_title.clone(),
        })
        .collect();
    PresentationAttention {
        controller_id: sdk_controller.to_string(),
        connection,
        remote_epoch: host.epoch.map(|e| e.to_string()),
        remote_sequence: is_ready.then_some(host.sequence),
        control_generation: is_ready.then(|| sdk_generation.to_string()),
        attention: entries,
        omitted_count: 0,
    }
}

fn to_presented_run(agent: &corvid_ai_agents::intelligence::NormalizedAgent) -> PresentedRun {
    PresentedRun {
        key: Some(PresentedRunKey {
            host_id: agent.key.host_id.to_string(),
            remote_epoch: agent.key.epoch.to_string(),
            agent_run_id: agent.key.agent_run_id.to_string(),
        }),
        availability: match agent.availability {
            NormalizedAvailability::Available => RunAvailability::Available as i32,
            NormalizedAvailability::Historical => RunAvailability::Historical as i32,
            NormalizedAvailability::Offline => RunAvailability::Offline as i32,
            NormalizedAvailability::CheckNeeded => RunAvailability::CheckNeeded as i32,
        },
        last_badge: to_wire_badge(agent.badge) as i32,
        provider: to_wire_provider(&agent.provider_id) as i32,
        provider_id: Some(agent.provider_id.clone()),
        confidence: EvidenceConfidence::Confirmed as i32,
        collection: AgentCollection::Healthy as i32,
        pending_requests: agent.pending_requests,
        unverified_requests: agent.unverified_requests,
        unseen_attention: agent.unseen_attention,
        latest_unseen_attention_id: agent.latest_unseen_attention_id.clone(),
        last_response_unix_ms: agent.response_observed_unix_ms,
        last_observed_unix_ms: agent.last_observed_unix_ms,
        session_title: agent.session_title.clone(),
        ..Default::default()
    }
}

fn to_wire_badge(badge: AgentBadge) -> WireAgentBadge {
    match badge {
        AgentBadge::Unknown => WireAgentBadge::Unspecified,
        AgentBadge::Ended => WireAgentBadge::Ended,
        AgentBadge::NeedsInput => WireAgentBadge::NeedsInput,
        AgentBadge::Working => WireAgentBadge::Working,
        AgentBadge::Ready => WireAgentBadge::Ready,
        AgentBadge::ResponseObserved => WireAgentBadge::ResponseObserved,
        AgentBadge::Interrupted => WireAgentBadge::Interrupted,
        AgentBadge::Error => WireAgentBadge::Error,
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

fn to_wire_provider(provider_id: &str) -> AgentProvider {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "claude" => AgentProvider::Claude,
        "codex" => AgentProvider::Codex,
        "antigravity" => AgentProvider::Antigravity,
        _ => AgentProvider::Terminal,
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
                agent_run_id: Uuid::from_u128(id),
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
                    agent_run_id: Uuid::from_u128(1),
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
                agent_run_id: Uuid::from_u128(1),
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
}
