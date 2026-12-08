use std::collections::BTreeMap;

use corvid_protocol::ProtocolFault;
use corvid_protocol::snapshot::SynchronizedSnapshot;
use corvid_protocol::wire::SnapshotEntity;
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::snapshot_entity::Body;
use uuid::Uuid;

use crate::state::{
    HubAgentKey, HubAgentRecord, HubAttentionKey, HubAttentionRecord, MAX_ATTENTION_PER_HOST,
    MAX_RUNS_PER_HOST,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSnapshot {
    pub epoch: Uuid,
    pub sequence: u64,
    pub agents: BTreeMap<HubAgentKey, HubAgentRecord>,
    pub attention: BTreeMap<HubAttentionKey, HubAttentionRecord>,
}

pub fn extract_host_snapshot(cache: &SynchronizedSnapshot) -> Result<HostSnapshot, ProtocolFault> {
    let host_id = parse_id(&cache.session().host_id)?;
    let epoch = parse_id(&cache.session().server_epoch)?;
    let snapshot = cache.snapshot();
    extract_host_snapshot_from_entities(host_id, epoch, snapshot.sequence(), snapshot.entities())
}

pub fn extract_host_snapshot_from_entities<'a>(
    host_id: Uuid,
    epoch: Uuid,
    sequence: u64,
    entities: impl IntoIterator<Item = &'a SnapshotEntity>,
) -> Result<HostSnapshot, ProtocolFault> {
    let entities: Vec<&'a SnapshotEntity> = entities.into_iter().collect();
    let mut pane_titles: BTreeMap<Uuid, String> = BTreeMap::new();
    let mut program_statuses = BTreeMap::new();

    for entry in &entities {
        match &entry.body {
            Some(Body::Workspace(workspace)) => {
                for tab in &workspace.tabs {
                    for node in &tab.nodes {
                        if let Some(NodeBody::PaneId(pane)) = &node.body {
                            let title = if tab.nodes.len() == 1 {
                                tab.manual_name.as_deref().unwrap_or(&node.title)
                            } else {
                                &node.title
                            };
                            let trimmed = title.trim();
                            if !trimmed.is_empty() {
                                pane_titles.insert(parse_id(pane)?, trimmed.to_owned());
                            }
                        }
                    }
                }
            }
            Some(Body::Terminal(terminal)) => {
                if let Some(status) = &terminal.program_status {
                    program_statuses.insert(terminal.terminal_id.as_str(), status.clone());
                }
            }
            _ => {}
        }
    }

    let mut agents = BTreeMap::new();
    for entry in &entities {
        if let Some(Body::Agent(agent)) = &entry.body
            && agent.parent_run_id.is_none()
        {
            if agents.len() >= MAX_RUNS_PER_HOST {
                break;
            }
            let summary = agent.summary.as_ref().ok_or_else(invalid)?;
            let location = summary.location.as_ref().ok_or_else(invalid)?;
            let agent_run_id = parse_id(&summary.agent_run_id)?;
            let terminal_id = parse_id(&summary.terminal_id)?;
            let workspace_id = parse_id(&location.workspace_id)?;
            let tab_id = parse_id(&location.tab_id)?;
            let pane_id = parse_id(&location.pane_id)?;
            let key = HubAgentKey {
                host_id,
                epoch,
                agent_run_id,
            };
            let last_observed_unix_ms = agent
                .activity_evidence
                .as_ref()
                .map(|ev| ev.observed_unix_ms)
                .filter(|ms| *ms != 0);
            let session_title = pane_titles.get(&pane_id).cloned();
            let program_status = program_statuses.get(summary.terminal_id.as_str()).cloned();
            agents.insert(
                key,
                HubAgentRecord {
                    key,
                    terminal_id,
                    workspace_id,
                    tab_id,
                    pane_id,
                    provider: summary.provider,
                    provider_id: summary.provider_id.clone(),
                    badge: summary.badge,
                    pending_requests: summary.pending_requests,
                    unverified_requests: summary.unverified_requests,
                    terminal_available: summary.terminal_available,
                    session_title,
                    program_status,
                    last_observed_unix_ms,
                    response_observed_unix_ms: summary.response_observed_unix_ms,
                },
            );
        }
    }

    let mut attention = BTreeMap::new();
    for entry in entities {
        if let Some(Body::Attention(alert)) = &entry.body {
            if attention.len() >= MAX_ATTENTION_PER_HOST {
                break;
            }
            if alert.acknowledged_unix_ms.is_some() {
                continue;
            }
            let agent_run_id = parse_id(&alert.agent_run_id)?;
            let agent_key = HubAgentKey {
                host_id,
                epoch,
                agent_run_id,
            };
            let Some(agent) = agents.get(&agent_key) else {
                continue;
            };
            let key = HubAttentionKey {
                host_id,
                epoch,
                agent_run_id,
                attention_id: alert.attention_id.clone(),
            };
            attention.insert(
                key.clone(),
                HubAttentionRecord {
                    key,
                    reason: alert.reason,
                    created_unix_ms: alert.created_unix_ms,
                    provider: agent.provider,
                    provider_id: agent.provider_id.clone(),
                    session_title: agent.session_title.clone(),
                    acknowledged: false,
                },
            );
        }
    }

    Ok(HostSnapshot {
        epoch,
        sequence,
        agents,
        attention,
    })
}

fn parse_id(raw: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(raw).map_err(|_| invalid())
}

fn invalid() -> ProtocolFault {
    ProtocolFault::new(
        "InvalidSnapshot",
        "invalid snapshot entity in hub extraction",
    )
}

#[cfg(test)]
mod tests {
    use corvid_protocol::snapshot::{SnapshotAssembler, WATCH_CAPABILITY};
    use corvid_protocol::wire::envelope::Body;
    use corvid_protocol::wire::layout_node_state::Body as NodeBody;
    use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
    use corvid_protocol::wire::{
        AgentActivity, AgentBadge, AgentCollection, AgentInfo, AgentLifecycle, AgentProcessState,
        AgentProvider, AgentState, AttentionReason, AttentionState, EvidenceConfidence,
        EvidenceSource, EvidenceState, LayoutNodeState, ProgramPhase, ProgramStatus, SnapshotBegin,
        SnapshotChunk, SnapshotEnd, SnapshotEntity, TabState, TerminalState, ViewSelection,
        WatchReady, WorkspaceState,
    };
    use corvid_protocol::{PeerRole, accept_hello, hello};

    use super::*;

    #[test]
    fn extracts_agents_attention_titles_and_program_status_from_snapshot() {
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let term_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();

        let greeting = hello(
            "h".into(),
            Some("ctrl".into()),
            vec![WATCH_CAPABILITY.into()],
        );
        let (session, _) = accept_hello(
            &greeting,
            PeerRole::Control,
            &host_id.to_string(),
            &epoch.to_string(),
            &[WATCH_CAPABILITY],
        )
        .unwrap();

        let evidence = EvidenceState {
            source: EvidenceSource::TerminalOsc as i32,
            source_version: "osc".into(),
            observed_unix_ms: 500,
            confidence: EvidenceConfidence::Confirmed as i32,
            ..Default::default()
        };
        let location = ViewSelection {
            workspace_id: ws_id.to_string(),
            tab_id: tab_id.to_string(),
            pane_id: pane_id.to_string(),
        };

        let entities = vec![
            SnapshotEntity {
                body: Some(EntityBody::Workspace(WorkspaceState {
                    workspace_id: ws_id.to_string(),
                    label: "Main".into(),
                    tabs: vec![TabState {
                        tab_id: tab_id.to_string(),
                        label: "Tab".into(),
                        manual_name: Some("Custom Tab".into()),
                        nodes: vec![LayoutNodeState {
                            title: "Inner".into(),
                            manual_name: None,
                            body: Some(NodeBody::PaneId(pane_id.to_string())),
                        }],
                    }],
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Terminal(TerminalState {
                    terminal_id: term_id.to_string(),
                    location: Some(location.clone()),
                    program_status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "aider".into(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Agent(Box::new(AgentState {
                    summary: Some(AgentInfo {
                        agent_run_id: run_id.to_string(),
                        terminal_id: term_id.to_string(),
                        location: Some(location),
                        provider: AgentProvider::Terminal as i32,
                        provider_id: Some("aider".into()),
                        process: AgentProcessState::Running as i32,
                        badge: AgentBadge::Working as i32,
                        collection: AgentCollection::Healthy as i32,
                        terminal_available: true,
                        ..Default::default()
                    }),
                    lifecycle: AgentLifecycle::Live as i32,
                    activity: AgentActivity::Working as i32,
                    lifecycle_evidence: Some(evidence.clone()),
                    process_evidence: Some(evidence.clone()),
                    activity_evidence: Some(evidence.clone()),
                    collection_evidence: Some(evidence),
                    ..Default::default()
                }))),
            },
            SnapshotEntity {
                body: Some(EntityBody::Attention(AttentionState {
                    agent_run_id: run_id.to_string(),
                    attention_id: "unseen".into(),
                    reason: AttentionReason::Input as i32,
                    created_unix_ms: 510,
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Attention(AttentionState {
                    agent_run_id: run_id.to_string(),
                    attention_id: "acked".into(),
                    reason: AttentionReason::Response as i32,
                    created_unix_ms: 400,
                    acknowledged_unix_ms: Some(450),
                    ..Default::default()
                })),
            },
        ];

        let mut assembler = SnapshotAssembler::new(session.clone(), "req".into(), true);
        let mut begin = session.envelope(
            Some("req".into()),
            Body::SnapshotBegin(SnapshotBegin {
                chunks: 1,
                capabilities: vec![WATCH_CAPABILITY.into()],
            }),
        );
        begin.subscription_id = Some("sub".into());
        begin.sequence = Some(42);
        assembler.push(begin).unwrap();

        let mut chunk = session.envelope(
            Some("req".into()),
            Body::SnapshotChunk(SnapshotChunk {
                index: 0,
                entities,
                history: Vec::new(),
            }),
        );
        chunk.subscription_id = Some("sub".into());
        chunk.sequence = Some(42);
        assembler.push(chunk).unwrap();

        let mut end = session.envelope(Some("req".into()), Body::SnapshotEnd(SnapshotEnd {}));
        end.subscription_id = Some("sub".into());
        end.sequence = Some(42);
        assembler.push(end).unwrap();

        let mut ready = session.envelope(None, Body::WatchReady(WatchReady {}));
        ready.subscription_id = Some("sub".into());
        ready.sequence = Some(42);
        let cache = assembler.push(ready).unwrap().unwrap();

        let extracted = extract_host_snapshot(&cache).unwrap();
        assert_eq!(extracted.epoch, epoch);
        assert_eq!(extracted.sequence, 42);
        assert_eq!(extracted.agents.len(), 1);
        let agent = extracted.agents.values().next().unwrap();
        assert_eq!(agent.provider_id.as_deref(), Some("aider"));
        assert_eq!(agent.session_title.as_deref(), Some("Custom Tab"));
        assert_eq!(
            agent.program_status.as_ref().map(|s| s.app.as_str()),
            Some("aider")
        );
        assert_eq!(extracted.attention.len(), 1);
        let att = extracted.attention.values().next().unwrap();
        assert_eq!(att.key.attention_id, "unseen");
        assert_eq!(att.provider_id.as_deref(), Some("aider"));
    }
}
