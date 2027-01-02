//! Projection from validated daemon snapshots into bounded Hub state.

use std::collections::BTreeMap;

use corvid_protocol::ProtocolFault;
use corvid_protocol::snapshot::{SynchronizedSnapshot, project_entities};
use corvid_protocol::wire::SnapshotEntity;
use uuid::Uuid;

use crate::state::{HubTerminalKey, HubTerminalRecord, MAX_TERMINALS_PER_HOST};

/// Normalized terminal/pane inventory extracted for a single host epoch and sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct HostSnapshot {
    pub epoch: Uuid,
    pub sequence: u64,
    pub terminals: BTreeMap<HubTerminalKey, HubTerminalRecord>,
}

/// Extracts a `HostSnapshot` from a synchronized client snapshot cache.
pub fn extract_host_snapshot(cache: &SynchronizedSnapshot) -> Result<HostSnapshot, ProtocolFault> {
    let host_id = parse_id(&cache.session().host_id)?;
    let epoch = parse_id(&cache.session().server_epoch)?;
    let snapshot = cache.snapshot();
    extract_host_snapshot_from_entities(host_id, epoch, snapshot.sequence(), snapshot.entities())
}

/// Projects raw validated `SnapshotEntity` records into a bounded `HostSnapshot`.
pub fn extract_host_snapshot_from_entities<'a>(
    host_id: Uuid,
    epoch: Uuid,
    sequence: u64,
    entities: impl IntoIterator<Item = &'a SnapshotEntity>,
) -> Result<HostSnapshot, ProtocolFault> {
    let projected = project_entities(host_id, epoch, sequence, entities)?;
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
                workspace_label: projected_terminal.workspace_label,
                pane_title: projected_terminal.pane_title,
                is_live: projected_terminal.is_live,
                program_status: projected_terminal.program_status,
                program_resume: projected_terminal.program_resume,
                reported_directory: projected_terminal.reported_directory,
                execution_context: projected_terminal.execution_context,
                user_vars: projected_terminal.user_vars,
                program_status_observed_unix_ms: projected_terminal.program_status_observed_unix_ms,
                last_input_unix_ms: projected_terminal.last_input_unix_ms,
                last_notification: projected_terminal.last_notification,
                process: projected_terminal.process,
            },
        );
    }

    Ok(HostSnapshot {
        epoch,
        sequence,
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
        LayoutNodeState, ProgramPhase, ProgramStatus, SnapshotBegin, SnapshotChunk, SnapshotEnd,
        SnapshotEntity, TabState, TerminalState, ViewSelection, WatchReady, WorkspaceState,
    };
    use corvid_protocol::{PeerRole, accept_hello, hello};

    use super::*;

    #[test]
    fn extracts_terminals_titles_and_program_status_from_snapshot() {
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
                            plugin_pane: None,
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
                    program_status_observed_unix_ms: Some(500),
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
        assert_eq!(terminal.workspace_label.as_deref(), Some("Main"));
        assert_eq!(terminal.pane_title.as_deref(), Some("Custom Tab"));
        assert_eq!(terminal.program_status_observed_unix_ms, Some(500));
        assert_eq!(
            terminal.program_status.as_ref().map(|s| s.app.as_str()),
            Some("aider")
        );
    }
}
