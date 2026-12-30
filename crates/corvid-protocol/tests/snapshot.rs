use corvid_protocol::snapshot::{
    EntityKey, SnapshotAssembler, SynchronizedSnapshot, WATCH_CAPABILITY,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    ClientKeymap, ClientState, Envelope, LayoutNodeState, PaneWriterView, SnapshotBegin,
    SnapshotChunk, SnapshotDelta, SnapshotEnd, SnapshotEntity, TabState, TerminalExitStatus,
    TerminalState, TuiInputMode, ViewSelection, Viewport, WatchReady, WorkspaceState,
};
use corvid_protocol::{PeerRole, Session, accept_hello, hello};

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
        &[WATCH_CAPABILITY],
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
                    resume_info: None,
                    saved_snapshot_unix_secs: None,
                    plugin_pane: None,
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

fn client() -> SnapshotEntity {
    SnapshotEntity {
        body: Some(EntityBody::Client(ClientState {
            client_id: "client".into(),
            connection_generation: 2,
            keymap: Some(ClientKeymap {
                tabs: true,
                panes: true,
            }),
            pane_writer_view: Some(PaneWriterView {
                terminal_id: "terminal".into(),
                selection: Some(location()),
                view_revision: 1,
                viewport: Some(Viewport {
                    cols: 80,
                    rows: 24,
                    cell_width_px: None,
                    cell_height_px: None,
                }),
                input_mode: TuiInputMode::Passthrough as i32,
                lease_generation: 2,
            }),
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
fn terminal_exit_status_accepts_valid_signals_and_rejects_invalid_ones() {
    let session = session();
    let mut cache = ready(&session);

    let valid = SnapshotDelta {
        upsert: vec![SnapshotEntity {
            body: Some(EntityBody::Terminal(TerminalState {
                terminal_id: "terminal".into(),
                location: Some(location()),
                exit_status: Some(TerminalExitStatus {
                    exit_code: 2,
                    signal: Some("SIGINT".into()),
                }),
                ..Default::default()
            })),
        }],
        remove: Vec::new(),
    };
    assert!(
        cache
            .apply(event(&session, BASE + 1, Body::SnapshotDelta(valid)))
            .unwrap()
    );

    for bad_signal in [String::new(), "bad\x1bsignal".into(), "S".repeat(65)] {
        let invalid = SnapshotDelta {
            upsert: vec![SnapshotEntity {
                body: Some(EntityBody::Terminal(TerminalState {
                    terminal_id: "terminal".into(),
                    location: Some(location()),
                    exit_status: Some(TerminalExitStatus {
                        exit_code: 1,
                        signal: Some(bad_signal),
                    }),
                    ..Default::default()
                })),
            }],
            remove: Vec::new(),
        };
        let fault = cache
            .apply(event(&session, BASE + 2, Body::SnapshotDelta(invalid)))
            .unwrap_err();
        assert_eq!(fault.code, "ResyncRequired");
    }
}

#[test]
fn rejects_saved_snapshot_unix_secs_on_split_node_and_accepts_on_pane() {
    use corvid_protocol::wire::{SplitAxis, SplitState};

    let session = session();
    let mut cache = ready(&session);

    let pane_update = SnapshotDelta {
        upsert: vec![SnapshotEntity {
            body: Some(EntityBody::Workspace(WorkspaceState {
                workspace_id: "workspace".into(),
                label: "Example".into(),
                tabs: vec![TabState {
                    manual_name: None,
                    tab_id: "tab".into(),
                    label: "Example tab".into(),
                    nodes: vec![LayoutNodeState {
                        title: String::new(),
                        resume_info: None,
                        saved_snapshot_unix_secs: Some(1_797_577_800),
                        plugin_pane: None,
                        body: Some(NodeBody::PaneId("pane".into())),
                    }],
                }],
            })),
        }],
        remove: Vec::new(),
    };
    assert!(
        cache
            .apply(event(&session, BASE + 1, Body::SnapshotDelta(pane_update)))
            .unwrap()
    );

    let invalid_split = SnapshotDelta {
        upsert: vec![SnapshotEntity {
            body: Some(EntityBody::Workspace(WorkspaceState {
                workspace_id: "workspace".into(),
                label: "Example".into(),
                tabs: vec![TabState {
                    manual_name: None,
                    tab_id: "tab".into(),
                    label: "Example tab".into(),
                    nodes: vec![
                        LayoutNodeState {
                            title: String::new(),
                            resume_info: None,
                            saved_snapshot_unix_secs: Some(1_797_577_800),
                            plugin_pane: None,
                            body: Some(NodeBody::Split(SplitState {
                                axis: SplitAxis::Horizontal as i32,
                                children: vec![1, 2],
                            })),
                        },
                        LayoutNodeState {
                            title: String::new(),
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                            plugin_pane: None,
                            body: Some(NodeBody::PaneId("pane-a".into())),
                        },
                        LayoutNodeState {
                            title: String::new(),
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                            plugin_pane: None,
                            body: Some(NodeBody::PaneId("pane-b".into())),
                        },
                    ],
                }],
            })),
        }],
        remove: Vec::new(),
    };
    let fault = cache
        .apply(event(
            &session,
            BASE + 2,
            Body::SnapshotDelta(invalid_split),
        ))
        .unwrap_err();
    assert_eq!(fault.code, "ResyncRequired");
}

#[test]
fn validates_plugin_pane_snapshot_metadata_and_terminal_exclusion() {
    use corvid_protocol::wire::{PluginPaneState, ProgramResumeInfo, SplitAxis, SplitState};

    let session = session();
    let plugin_meta = PluginPaneState {
        plugin_id: "corvid.code-reader".into(),
        view_kind: "code_reader".into(),
        state_json: Some(r#"{"path":"src/lib.rs"}"#.into()),
        status_summary: Some("Reading lib.rs".into()),
    };

    let apply_ws = |nodes: Vec<LayoutNodeState>, extra: Vec<SnapshotEntity>| {
        let mut cache = ready(&session);
        let mut upsert = vec![SnapshotEntity {
            body: Some(EntityBody::Workspace(WorkspaceState {
                workspace_id: "workspace".into(),
                label: "Example".into(),
                tabs: vec![TabState {
                    manual_name: None,
                    tab_id: "tab".into(),
                    label: "Plugin".into(),
                    nodes,
                }],
            })),
        }];
        upsert.extend(extra);
        cache.apply(event(
            &session,
            BASE + 1,
            Body::SnapshotDelta(SnapshotDelta {
                upsert,
                remove: Vec::new(),
            }),
        ))
    };

    // Valid plugin pane succeeds.
    assert!(
        apply_ws(
            vec![LayoutNodeState {
                title: "Code Reader".into(),
                plugin_pane: Some(plugin_meta.clone()),
                body: Some(NodeBody::PaneId("pane".into())),
                ..Default::default()
            }],
            Vec::new(),
        )
        .unwrap()
    );

    // Split carrying plugin_pane is rejected.
    let err = apply_ws(
        vec![
            LayoutNodeState {
                plugin_pane: Some(plugin_meta.clone()),
                body: Some(NodeBody::Split(SplitState {
                    axis: SplitAxis::Horizontal as i32,
                    children: vec![1, 2],
                })),
                ..Default::default()
            },
            LayoutNodeState {
                body: Some(NodeBody::PaneId("pane-a".into())),
                ..Default::default()
            },
            LayoutNodeState {
                body: Some(NodeBody::PaneId("pane-b".into())),
                ..Default::default()
            },
        ],
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.code, "ResyncRequired");

    // Plugin pane carrying resume_info or saved_snapshot_unix_secs is rejected.
    let err = apply_ws(
        vec![LayoutNodeState {
            plugin_pane: Some(plugin_meta.clone()),
            resume_info: Some(ProgramResumeInfo {
                program: "claude".into(),
                cwd: None,
                reported_unix_secs: 1,
                arg_count: 1,
                osc_7577: true,
                source_plugin_id: None,
            }),
            body: Some(NodeBody::PaneId("pane".into())),
            ..Default::default()
        }],
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.code, "ResyncRequired");

    let err = apply_ws(
        vec![LayoutNodeState {
            plugin_pane: Some(plugin_meta.clone()),
            saved_snapshot_unix_secs: Some(1_797_577_800),
            body: Some(NodeBody::PaneId("pane".into())),
            ..Default::default()
        }],
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.code, "ResyncRequired");

    // Live terminal occupying a plugin pane is rejected.
    let err = apply_ws(
        vec![LayoutNodeState {
            plugin_pane: Some(plugin_meta),
            body: Some(NodeBody::PaneId("pane".into())),
            ..Default::default()
        }],
        vec![terminal()],
    )
    .unwrap_err();
    assert_eq!(err.code, "ResyncRequired");

    // Invalid state_json and oversized state_json are rejected.
    for bad_json in [
        "not json".to_owned(),
        format!(
            "\"{}\"",
            "x".repeat(corvid_protocol::MAX_PLUGIN_PANE_STATE_BYTES)
        ),
    ] {
        let err = apply_ws(
            vec![LayoutNodeState {
                plugin_pane: Some(PluginPaneState {
                    plugin_id: "corvid.code-reader".into(),
                    view_kind: "code_reader".into(),
                    state_json: Some(bad_json),
                    status_summary: None,
                }),
                body: Some(NodeBody::PaneId("pane".into())),
                ..Default::default()
            }],
            Vec::new(),
        )
        .unwrap_err();
        assert_eq!(err.code, "ResyncRequired");
    }
}
