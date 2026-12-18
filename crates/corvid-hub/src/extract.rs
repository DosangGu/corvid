use std::collections::{BTreeMap, BTreeSet};

use corvid_protocol::ProtocolFault;
use corvid_protocol::snapshot::{SynchronizedSnapshot, project_entities};
use corvid_protocol::wire::SnapshotEntity;
use uuid::Uuid;

use crate::state::{
    HubAttentionKey, HubAttentionRecord, HubTerminalKey, HubTerminalRecord, MAX_ATTENTION_PER_HOST,
    MAX_TERMINALS_PER_HOST,
};

#[derive(Clone, Debug, PartialEq)]
pub struct HostSnapshot {
    pub epoch: Uuid,
    pub sequence: u64,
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
    let mut terminals = BTreeMap::new();
    let mut live_terminal_ids = BTreeSet::new();
    for (pane_id, projected_terminal) in projected.terminals {
        if terminals.len() >= MAX_TERMINALS_PER_HOST {
            break;
        }
        if projected_terminal.is_live
            && let Some(terminal_id) = projected_terminal.terminal_id
        {
            live_terminal_ids.insert(terminal_id);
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
                program_observed_unix_ms: projected_terminal.program_observed_unix_ms,
                response_observed_unix_ms: projected_terminal.response_observed_unix_ms,
                response_pending: projected_terminal.response_pending,
            },
        );
    }

    let mut attention = BTreeMap::new();
    for alert in projected.attention {
        if attention.len() >= MAX_ATTENTION_PER_HOST {
            break;
        }
        if alert.acknowledged_unix_ms.is_some() || !live_terminal_ids.contains(&alert.terminal_id) {
            continue;
        }
        let key = HubAttentionKey {
            host_id,
            epoch,
            terminal_id: alert.terminal_id,
            attention_id: alert.attention_id,
        };
        attention.insert(
            key.clone(),
            HubAttentionRecord {
                key,
                reason: alert.reason,
                created_unix_ms: alert.created_unix_ms,
                app_id: alert.app_id,
                session_title: alert.session_title,
                acknowledged: false,
            },
        );
    }

    Ok(HostSnapshot {
        epoch,
        sequence,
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
        AttentionReason, AttentionState, LayoutNodeState, ProgramPhase, ProgramStatus,
        SnapshotBegin, SnapshotChunk, SnapshotEnd, SnapshotEntity, TabState, TerminalState,
        ViewSelection, WatchReady, WorkspaceState,
    };
    use corvid_protocol::{PeerRole, accept_hello, hello};

    use super::*;

    #[test]
    fn extracts_terminals_attention_titles_and_program_status_from_snapshot() {
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let term_id = Uuid::new_v4();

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
                            body: Some(NodeBody::PaneId(pane_id.to_string())),
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                        }],
                    }],
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Terminal(TerminalState {
                    terminal_id: term_id.to_string(),
                    location: Some(location),
                    program_status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "aider".into(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                    program_observed_unix_ms: Some(500),
                    response_observed_unix_ms: None,
                    response_pending: false,
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Attention(AttentionState {
                    terminal_id: term_id.to_string(),
                    attention_id: "unseen".into(),
                    reason: AttentionReason::Input as i32,
                    created_unix_ms: 510,
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(EntityBody::Attention(AttentionState {
                    terminal_id: term_id.to_string(),
                    attention_id: "acked".into(),
                    reason: AttentionReason::Response as i32,
                    created_unix_ms: 400,
                    acknowledged_unix_ms: Some(450),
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
            Body::SnapshotChunk(SnapshotChunk { index: 0, entities }),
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
        assert_eq!(extracted.terminals.len(), 1);
        let terminal = extracted.terminals.values().next().unwrap();
        assert_eq!(terminal.terminal_id, Some(term_id));
        assert_eq!(terminal.pane_title.as_deref(), Some("Custom Tab"));
        assert_eq!(terminal.program_observed_unix_ms, Some(500));
        assert_eq!(
            terminal.program_status.as_ref().map(|s| s.app.as_str()),
            Some("aider")
        );
        assert_eq!(extracted.attention.len(), 1);
        let att = extracted.attention.values().next().unwrap();
        assert_eq!(att.key.attention_id, "unseen");
        assert_eq!(att.app_id.as_deref(), Some("aider"));
        assert_eq!(att.session_title.as_deref(), Some("Custom Tab"));
    }
}
