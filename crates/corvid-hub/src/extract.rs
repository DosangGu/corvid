use std::collections::BTreeMap;

use corvid_protocol::ProtocolFault;
use corvid_protocol::snapshot::{SynchronizedSnapshot, project_entities};
use corvid_protocol::wire::SnapshotEntity;
use uuid::Uuid;

use crate::state::{
    HubAgentKey, HubAgentRecord, HubAttentionKey, HubAttentionRecord, HubTerminalKey,
    HubTerminalRecord, MAX_ATTENTION_PER_HOST, MAX_RUNS_PER_HOST, MAX_TERMINALS_PER_HOST,
};

#[derive(Clone, Debug, PartialEq)]
pub struct HostSnapshot {
    pub epoch: Uuid,
    pub sequence: u64,
    pub agents: BTreeMap<HubAgentKey, HubAgentRecord>,
    pub attention: BTreeMap<HubAttentionKey, HubAttentionRecord>,
    pub terminals: BTreeMap<HubTerminalKey, HubTerminalRecord>,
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
    let projected = project_entities(host_id, epoch, sequence, entities)?;
    let mut agents = BTreeMap::new();
    for (agent_run_id, projected_agent) in projected.agents {
        if agents.len() >= MAX_RUNS_PER_HOST {
            break;
        }
        let loc = projected_agent.location.as_ref().ok_or_else(invalid)?;
        let key = HubAgentKey {
            host_id,
            epoch,
            agent_run_id,
        };
        agents.insert(
            key,
            HubAgentRecord {
                key,
                terminal_id: projected_agent.terminal_id,
                workspace_id: loc.workspace_id,
                tab_id: loc.tab_id,
                pane_id: loc.pane_id,
                provider: projected_agent.summary.provider,
                provider_id: projected_agent.summary.provider_id,
                badge: projected_agent.summary.badge,
                pending_requests: projected_agent.summary.pending_requests,
                unverified_requests: projected_agent.summary.unverified_requests,
                terminal_available: projected_agent.summary.terminal_available,
                session_title: projected_agent.session_title,
                program_status: projected_agent.program_status,
                program_resume: projected_agent.program_resume,
                last_observed_unix_ms: projected_agent.activity_observed_unix_ms,
                response_observed_unix_ms: projected_agent.summary.response_observed_unix_ms,
            },
        );
    }

    let mut attention = BTreeMap::new();
    for alert in projected.attention {
        if attention.len() >= MAX_ATTENTION_PER_HOST {
            break;
        }
        if alert.acknowledged_unix_ms.is_some() {
            continue;
        }
        let agent_key = HubAgentKey {
            host_id,
            epoch,
            agent_run_id: alert.agent_run_id,
        };
        if !agents.contains_key(&agent_key) {
            continue;
        }
        let key = HubAttentionKey {
            host_id,
            epoch,
            agent_run_id: alert.agent_run_id,
            attention_id: alert.attention_id,
        };
        attention.insert(
            key.clone(),
            HubAttentionRecord {
                key,
                reason: alert.reason,
                created_unix_ms: alert.created_unix_ms,
                provider: alert.provider,
                provider_id: alert.provider_id,
                session_title: alert.session_title,
                acknowledged: false,
            },
        );
    }

    let mut terminals = BTreeMap::new();
    for (pane_id, projected_terminal) in projected.terminals {
        if terminals.len() >= MAX_TERMINALS_PER_HOST {
            break;
        }
        let key = HubTerminalKey {
            host_id,
            epoch,
            pane_id,
        };
        terminals.insert(
            key,
            HubTerminalRecord {
                key,
                workspace_id: projected_terminal.location.workspace_id,
                tab_id: projected_terminal.location.tab_id,
                terminal_id: projected_terminal.terminal_id,
                pane_title: projected_terminal.pane_title,
                is_live: projected_terminal.is_live,
                program_status: projected_terminal.program_status,
                program_resume: projected_terminal.program_resume,
                reported_directory: projected_terminal.reported_directory,
                execution_context: projected_terminal.execution_context,
                user_vars: projected_terminal.user_vars,
            },
        );
    }

    Ok(HostSnapshot {
        epoch,
        sequence,
        agents,
        attention,
        terminals,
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
                            resume_info: None,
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
