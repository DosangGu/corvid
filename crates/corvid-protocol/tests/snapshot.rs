use corvid_protocol::snapshot::{
    EntityKey, HISTORY_CAPABILITY, SnapshotAssembler, SynchronizedSnapshot, WATCH_CAPABILITY,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AgentActivity, AgentBadge, AgentCollection, AgentInfo, AgentLifecycle, AgentProcessState,
    AgentProvider, AgentState, ClientState, Envelope, EvidenceConfidence, EvidenceSource,
    EvidenceState, HistoricalRequest, HistoricalRun, InputRequestKind, InputRequestStatus,
    LayoutNodeState, RequestState, SnapshotBegin, SnapshotChunk, SnapshotDelta, SnapshotEnd,
    SnapshotEntity, TabState, TerminalState, ViewSelection, Viewport, WatchReady, WorkspaceState,
    WriterLeaseState,
};
use corvid_protocol::{PeerRole, Session, accept_hello, decode_envelope, hello};
use prost::Message;

const BASE: u64 = (1 << 53) + 40;

fn session() -> Session {
    let hello = hello(
        "greeting".into(),
        Some("controller".into()),
        vec![WATCH_CAPABILITY.into()],
    );
    accept_hello(
        &hello,
        PeerRole::Control,
        "host",
        "epoch",
        &[WATCH_CAPABILITY, HISTORY_CAPABILITY],
    )
    .unwrap()
    .0
}

fn base(session: &Session, body: Body) -> Envelope {
    let mut frame = session.envelope(Some("snapshot-request".into()), body);
    frame.subscription_id = Some("watch-id".into());
    frame.sequence = Some(BASE);
    frame
}

fn event(session: &Session, sequence: u64, body: Body) -> Envelope {
    let mut frame = session.envelope(None, body);
    frame.subscription_id = Some("watch-id".into());
    frame.sequence = Some(sequence);
    frame
}

fn workspace() -> SnapshotEntity {
    SnapshotEntity {
        body: Some(EntityBody::Workspace(WorkspaceState {
            workspace_id: "workspace".into(),
            label: "Example".into(),
            tabs: vec![TabState {
                manual_name: None,
                tab_id: "tab".into(),
                label: "Example tab".into(),
                nodes: vec![LayoutNodeState {
                    title: String::new(),
                    manual_name: None,
                    resume_info: None,
                    body: Some(NodeBody::PaneId("pane".into())),
                }],
            }],
        })),
    }
}

fn location() -> ViewSelection {
    ViewSelection {
        workspace_id: "workspace".into(),
        tab_id: "tab".into(),
        pane_id: "pane".into(),
    }
}

fn terminal() -> SnapshotEntity {
    SnapshotEntity {
        body: Some(EntityBody::Terminal(TerminalState {
            terminal_id: "terminal".into(),
            location: Some(location()),
            ..Default::default()
        })),
    }
}

fn live_agent() -> AgentState {
    let evidence = EvidenceState {
        source: EvidenceSource::ProviderHook as i32,
        source_version: "fixture".into(),
        confidence: EvidenceConfidence::Confirmed as i32,
        ..Default::default()
    };
    AgentState {
        summary: Some(AgentInfo {
            agent_run_id: "run".into(),
            terminal_id: "terminal".into(),
            location: Some(location()),
            provider: AgentProvider::Claude as i32,
            process: AgentProcessState::Running as i32,
            badge: AgentBadge::Unknown as i32,
            collection: AgentCollection::Healthy as i32,
            terminal_available: true,
            ..Default::default()
        }),
        lifecycle: AgentLifecycle::Live as i32,
        activity: AgentActivity::Unknown as i32,
        lifecycle_evidence: Some(evidence.clone()),
        process_evidence: Some(evidence.clone()),
        activity_evidence: Some(evidence.clone()),
        collection_evidence: Some(evidence),
        ..Default::default()
    }
}

fn client() -> SnapshotEntity {
    SnapshotEntity {
        body: Some(EntityBody::Client(ClientState {
            pane_writer_view: None,
            client_id: "client".into(),
            connection_generation: 2,
            terminal_id: Some("terminal".into()),
            selection: Some(location()),
            view_revision: Some(1),
            viewport: Some(Viewport {
                cols: 80,
                rows: 24,
                cell_width_px: None,
                cell_height_px: None,
            }),
            writer_leases: vec![WriterLeaseState {
                workspace_id: "workspace".into(),
                generation: 2,
            }],
            bindings: Vec::new(),
            ..Default::default()
        })),
    }
}

fn staged(session: &Session) -> SnapshotAssembler {
    let mut assembler = SnapshotAssembler::new(session.clone(), "snapshot-request".into(), true);
    let begin = SnapshotBegin {
        chunks: 1,
        capabilities: session.capabilities.clone(),
    };
    let chunk = SnapshotChunk {
        index: 0,
        entities: vec![workspace()],
        ..Default::default()
    };
    for body in [
        Body::SnapshotBegin(begin),
        Body::SnapshotChunk(chunk),
        Body::SnapshotEnd(SnapshotEnd {}),
    ] {
        assert!(assembler.push(base(session, body)).unwrap().is_none());
    }
    assembler
}

fn historical_run() -> HistoricalRun {
    HistoricalRun {
        server_epoch: "previous-epoch".into(),
        agent_run_id: "old-run".into(),
        terminal_id: "old-terminal".into(),
        last_location: Some(location()),
        provider: AgentProvider::Claude as i32,
        last_lifecycle: AgentLifecycle::Live as i32,
        last_process: AgentProcessState::Running as i32,
        last_activity: AgentActivity::Working as i32,
        last_evidence: Some(EvidenceState {
            source: EvidenceSource::ProviderHook as i32,
            source_version: "fixture".into(),
            confidence: EvidenceConfidence::Confirmed as i32,
            ..Default::default()
        }),
        requests: vec![HistoricalRequest {
            request_id: "old-question".into(),
            kind: InputRequestKind::Question as i32,
            status: InputRequestStatus::Unverified as i32,
        }],
        ..Default::default()
    }
}

fn begin_history(session: &Session) -> SnapshotAssembler {
    let mut assembler = SnapshotAssembler::new(session.clone(), "snapshot-request".into(), true);
    let begin = Body::SnapshotBegin(SnapshotBegin {
        chunks: 2,
        capabilities: session.capabilities.clone(),
    });
    assert!(assembler.push(base(session, begin)).unwrap().is_none());
    let chunk = Body::SnapshotChunk(SnapshotChunk {
        entities: vec![workspace()],
        ..Default::default()
    });
    assert!(assembler.push(base(session, chunk)).unwrap().is_none());
    assembler
}

#[test]
fn prior_epoch_runs_stay_outside_the_live_entity_graph() {
    let session = session();
    let run = historical_run();
    let mut assembler = begin_history(&session);
    let chunk = Body::SnapshotChunk(SnapshotChunk {
        index: 1,
        history: vec![run.clone()],
        ..Default::default()
    });
    assert!(assembler.push(base(&session, chunk)).unwrap().is_none());
    assert!(
        assembler
            .push(base(&session, Body::SnapshotEnd(SnapshotEnd {})))
            .unwrap()
            .is_none()
    );
    let mut watch = assembler
        .push(event(&session, BASE, Body::WatchReady(WatchReady {})))
        .unwrap()
        .unwrap();
    assert_eq!(watch.snapshot().entities().count(), 1);
    assert!(watch.apply(attach(&session, BASE + 1)).unwrap());
    assert_eq!(watch.snapshot().history(), &[run]);
}

#[test]
fn a_snapshot_rejects_current_epoch_runs_and_pending_requests_in_history() {
    let session = session();
    let mut wrong_epoch = historical_run();
    wrong_epoch.server_epoch.clone_from(&session.server_epoch);
    let mut pending = historical_run();
    pending.requests[0].status = InputRequestStatus::Pending as i32;
    let duplicate = historical_run();
    for history in [
        vec![wrong_epoch],
        vec![pending],
        vec![duplicate.clone(), duplicate],
    ] {
        let mut assembler = begin_history(&session);
        let chunk = Body::SnapshotChunk(SnapshotChunk {
            index: 1,
            history,
            ..Default::default()
        });
        assert_eq!(
            assembler.push(base(&session, chunk)).err().unwrap().code,
            "ResyncRequired"
        );
    }
}

fn ready(session: &Session) -> SynchronizedSnapshot {
    staged(session)
        .push(event(session, BASE, Body::WatchReady(WatchReady {})))
        .unwrap()
        .unwrap()
}

fn attach(session: &Session, sequence: u64) -> Envelope {
    event(
        session,
        sequence,
        Body::SnapshotDelta(SnapshotDelta {
            upsert: vec![client(), terminal()],
            remove: Vec::new(),
        }),
    )
}

#[test]
fn staged_snapshot_applies_atomic_deltas_through_the_exact_watermark() {
    let session = session();
    let mut assembler = staged(&session);
    assert!(
        assembler
            .push(attach(&session, BASE + 1))
            .unwrap()
            .is_none()
    );

    let snapshot = assembler
        .push(event(&session, BASE + 1, Body::WatchReady(WatchReady {})))
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.snapshot().sequence(), BASE + 1);
    assert_eq!(snapshot.snapshot().entities().count(), 3);
    assert_eq!(snapshot.subscription_id(), Some("watch-id"));
}

#[test]
fn missing_chunks_and_unapplied_watermarks_cannot_publish_ready() {
    let session = session();
    let mut assembler = SnapshotAssembler::new(session.clone(), "snapshot-request".into(), true);
    let begin = SnapshotBegin {
        chunks: 2,
        capabilities: session.capabilities.clone(),
    };
    assert!(
        assembler
            .push(base(&session, Body::SnapshotBegin(begin)))
            .unwrap()
            .is_none()
    );
    let Err(fault) = assembler.push(base(&session, Body::SnapshotEnd(SnapshotEnd {}))) else {
        panic!("incomplete snapshot was accepted");
    };
    assert_eq!(fault.code, "ResyncRequired");

    let Err(fault) =
        staged(&session).push(event(&session, BASE + 1, Body::WatchReady(WatchReady {})))
    else {
        panic!("watermark was accepted before its delta");
    };
    assert_eq!(fault.code, "ResyncRequired");
}

#[test]
fn duplicate_sequences_are_idempotent_and_gaps_invalidate_the_watch() {
    let session = session();
    let mut cache = ready(&session);
    assert!(cache.apply(attach(&session, BASE + 1)).unwrap());
    assert!(!cache.apply(attach(&session, BASE + 1)).unwrap());
    let fault = cache.apply(attach(&session, BASE + 3)).unwrap_err();
    assert_eq!(fault.code, "ResyncRequired");
    assert!(!cache.is_valid());
    assert_eq!(cache.snapshot().sequence(), BASE + 1);
    assert_eq!(cache.snapshot().entities().count(), 3);
}

#[test]
fn unknown_live_lifecycle_invalidates_watch_and_rolls_back_the_transaction() {
    let session = session();
    let mut cache = ready(&session);
    let mut agent = live_agent();
    let initial = SnapshotDelta {
        upsert: vec![
            terminal(),
            SnapshotEntity {
                body: Some(EntityBody::Agent(Box::new(agent.clone()))),
            },
        ],
        remove: Vec::new(),
    };
    assert!(
        cache
            .apply(event(&session, BASE + 1, Body::SnapshotDelta(initial)))
            .unwrap()
    );
    let before: Vec<_> = cache.snapshot().entities().cloned().collect();

    agent.lifecycle = 999;
    let incompatible = SnapshotDelta {
        upsert: vec![
            client(),
            SnapshotEntity {
                body: Some(EntityBody::Agent(Box::new(agent))),
            },
        ],
        remove: Vec::new(),
    };
    let frame = event(&session, BASE + 2, Body::SnapshotDelta(incompatible));
    let decoded = decode_envelope(&frame.encode_to_vec()).unwrap();
    let fault = cache.apply(decoded).unwrap_err();
    assert_eq!(fault.code, "ResyncRequired");
    assert!(!cache.is_valid());
    assert_eq!(cache.snapshot().sequence(), BASE + 1);
    assert!(cache.snapshot().entities().eq(&before));
}

#[test]
fn unknown_request_status_during_catch_up_prevents_watch_readiness() {
    let session = session();
    let mut assembler = staged(&session);
    let agent = live_agent();
    let request = RequestState {
        agent_run_id: "run".into(),
        request_id: "question".into(),
        kind: InputRequestKind::Question as i32,
        status: 999,
        evidence: agent.activity_evidence.clone(),
    };
    let delta = SnapshotDelta {
        upsert: vec![
            terminal(),
            SnapshotEntity {
                body: Some(EntityBody::Agent(Box::new(agent))),
            },
            SnapshotEntity {
                body: Some(EntityBody::Request(request)),
            },
        ],
        remove: Vec::new(),
    };
    let Err(fault) = assembler.push(event(&session, BASE + 1, Body::SnapshotDelta(delta))) else {
        panic!("unknown request status was accepted");
    };
    assert_eq!(fault.code, "ResyncRequired");
    let Err(fault) = assembler.push(event(&session, BASE + 1, Body::WatchReady(WatchReady {})))
    else {
        panic!("an incompatible watch became ready");
    };
    assert_eq!(fault.code, "ResyncRequired");
}

#[test]
fn a_delta_cannot_remove_a_terminal_still_referenced_by_a_client() {
    let session = session();
    let mut cache = ready(&session);
    assert!(cache.apply(attach(&session, BASE + 1)).unwrap());
    let reference = EntityKey::from_entity(&terminal()).unwrap().reference();
    let removal = SnapshotDelta {
        upsert: Vec::new(),
        remove: vec![reference],
    };
    let fault = cache
        .apply(event(&session, BASE + 2, Body::SnapshotDelta(removal)))
        .unwrap_err();
    assert_eq!(fault.code, "ResyncRequired");
    assert!(!cache.is_valid());
    assert_eq!(cache.snapshot().sequence(), BASE + 1);
    assert!(
        cache
            .snapshot()
            .entities()
            .any(|entity| *entity == terminal())
    );
}

#[test]
fn events_from_another_epoch_leave_the_previous_cache_intact() {
    let session = session();
    let mut cache = ready(&session);
    let mut next = attach(&session, BASE + 1);
    next.server_epoch = Some("different-epoch".into());
    assert_eq!(cache.apply(next).unwrap_err().code, "EpochMismatch");
    assert!(!cache.is_valid());
    assert_eq!(cache.snapshot().sequence(), BASE);
    assert_eq!(cache.snapshot().entities().count(), 1);
}

#[test]
fn validates_extensible_provider_id_on_terminal_agent_and_rejects_invalid_ids() {
    let session = session();
    let mut cache = ready(&session);
    assert!(
        cache
            .apply(event(
                &session,
                BASE + 1,
                Body::SnapshotDelta(SnapshotDelta {
                    upsert: vec![terminal()],
                    remove: Vec::new(),
                }),
            ))
            .unwrap()
    );

    let mut valid = live_agent();
    let valid_summary = valid.summary.as_mut().unwrap();
    valid_summary.provider = AgentProvider::Terminal as i32;
    valid_summary.provider_id = Some("aider".into());
    assert!(
        cache
            .apply(event(
                &session,
                BASE + 2,
                Body::SnapshotDelta(SnapshotDelta {
                    upsert: vec![SnapshotEntity {
                        body: Some(EntityBody::Agent(Box::new(valid))),
                    }],
                    remove: Vec::new(),
                }),
            ))
            .unwrap()
    );

    let mut invalid = live_agent();
    let invalid_summary = invalid.summary.as_mut().unwrap();
    invalid_summary.provider = AgentProvider::Terminal as i32;
    invalid_summary.provider_id = Some("Bad/Provider".into());
    let fault = cache
        .apply(event(
            &session,
            BASE + 3,
            Body::SnapshotDelta(SnapshotDelta {
                upsert: vec![SnapshotEntity {
                    body: Some(EntityBody::Agent(Box::new(invalid))),
                }],
                remove: Vec::new(),
            }),
        ))
        .unwrap_err();
    assert_eq!(fault.code, "ResyncRequired");
}
