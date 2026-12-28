use std::ffi::OsString;
use std::time::Duration;

use corvid_core::layout::{Axis, CloseTarget, Layout, PluginPaneSpec};
use corvid_core::{KEY_LEADER, Viewport};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, CreateView, FlipSplitAxis, InputChunk, MoveTabPane, PaneArrangeEdge,
    PluginPaneCreate, RearrangeTabPanes, RouteToken, SetTabAutoTitle, SplitAxis, SwapTabPanes,
    UpdatePluginPane, ViewSelection, Viewport as WireViewport,
};
use corvid_protocol::{
    CLOSE_VIEW_CAPABILITY, COMMAND_TIMEOUT, CREATE_VIEW_CAPABILITY, Frame, FrameRole,
    PLUGIN_PANES_CAPABILITY, check_hello_result, decode_envelope, hello,
};
use uuid::Uuid;

use super::{AttachFailure, AttachTarget, Closed, Destination, Workspaces};
use crate::runtime::executor::time::timeout;
use crate::sync::metadata::{self, MetadataUpdates, SavedProgramResume};
use crate::terminal::{Keymap, Launch, TuiViewport};

fn sample_spec(view_kind: &str, title: Option<&str>) -> PluginPaneSpec {
    PluginPaneSpec {
        plugin_id: "corvid.code-reader".to_owned(),
        view_kind: view_kind.to_owned(),
        title: title.map(str::to_owned),
        state_json: Some(r#"{"path":"src/lib.rs"}"#.to_owned()),
        status_summary: None,
    }
}

fn target(plugin_panes_enabled: bool, with_sleep: bool) -> AttachTarget {
    AttachTarget {
        terminal_id: None,
        workspace: None,
        tab: None,
        pane: None,
        new_workspace: None,
        workspace_directory: None,
        fallback_directory: None,
        new_tab: None,
        keymap: Keymap {
            tabs: true,
            panes: true,
            close: true,
            ..Keymap::default()
        },
        viewport: TuiViewport {
            outer: Viewport::new(80, 24).expect("valid viewport"),
            status_bar: false,
            cell_width_px: 0,
            cell_height_px: 0,
        },
        launch: with_sleep.then(|| Launch {
            argv: ["/bin/sleep", "30"].map(OsString::from).to_vec(),
            cwd: None,
            display_label: None,
            if_empty: true,
            use_shell_env: false,
        }),
        take_over: false,
        expected_terminal: None,
        resume_token: None,
        issue_resume_token: false,
        offer_recovery: false,
        terminal_colors: None,
        palette_shortcut_hint: None,
        plugin_panes_enabled,
    }
}

#[compio::test]
async fn plugin_pane_split_fences_terminal_keeps_preview_and_handles_close() {
    let metadata = MetadataUpdates::in_memory(Layout::empty_terminal());
    let workspaces = Workspaces::new(metadata.clone());
    let client_id = Uuid::new_v4();

    let term_active = workspaces
        .attach(client_id, target(true, true), None)
        .await
        .expect("attach terminal");
    let term_loc = term_active.location;
    let (old_term_handle, old_term_route) = term_active
        .terminal_handle()
        .expect("terminal active has handle");

    // Split terminal pane with a plugin pane (Terminal -> Plugin).
    let switched = workspaces
        .switch(
            &term_active,
            Destination::SplitPlugin(Axis::Horizontal, sample_spec("code_reader", Some("Reader"))),
        )
        .await
        .expect("switch to plugin pane")
        .expect("switched");
    let mut plugin_active = switched.active;
    let plugin_loc = plugin_active.location;
    assert_ne!(plugin_loc, term_loc);
    assert!(plugin_active.is_plugin_pane());
    assert_eq!(plugin_active.route.terminal_id, None);

    // Client releases terminal writer claim and publishes pane_writer_view = None.
    let clients = workspaces.clients().await.clients;
    assert_eq!(clients.len(), 1);
    assert!(clients[0].pane_writer_view.is_none());
    let claims_empty = workspaces
        .registry
        .request(|registry| registry.pane_claims.is_empty())
        .await;
    assert!(
        claims_empty,
        "switching to plugin pane must release pane_claims"
    );

    // Old terminal route is fenced (lease revoked, stale fence/input rejected with StaleRoute).
    let stale_fence = old_term_handle
        .fence(old_term_route)
        .await
        .expect_err("fencing retired terminal route must fail");
    assert_eq!(stale_fence.code, "StaleRoute");
    let mut old_term = term_active;
    timeout(COMMAND_TIMEOUT, async {
        let rx = old_term.terminal_events_mut().expect("old terminal events");
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("fenced terminal event channel must close");
    drop(old_term);

    // Sibling terminal stays alive and eligible for preview_handles.
    let previews = workspaces
        .preview_handles(&plugin_active, plugin_loc.tab)
        .await;
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].0, term_loc.pane);

    // UpdatePluginPane updates title, state_json, and status_summary in persisted layout.
    workspaces
        .update_plugin_pane(
            &plugin_active,
            plugin_loc,
            Some(Some("Updated Reader".to_owned())),
            Some(Some(r#"{"path":"src/main.rs","line":10}"#.to_owned())),
            Some(Some("Step 1/4: entrypoints".to_owned())),
        )
        .await
        .expect("update plugin pane");
    let updated_spec = metadata
        .layout()
        .plugin_pane(plugin_loc)
        .cloned()
        .expect("plugin spec exists");
    assert_eq!(updated_spec.title.as_deref(), Some("Updated Reader"));
    assert_eq!(
        updated_spec.state_json.as_deref(),
        Some(r#"{"path":"src/main.rs","line":10}"#)
    );
    assert_eq!(
        updated_spec.status_summary.as_deref(),
        Some("Step 1/4: entrypoints")
    );

    // restart_terminal rejects a plugin pane.
    let restart_err = workspaces
        .restart_terminal(client_id, plugin_loc)
        .await
        .unwrap_err();
    assert_eq!(restart_err.code, "InvalidArgument");

    // Plugin -> Plugin transition (new plugin tab).
    let tab_switched = workspaces
        .switch(
            &plugin_active,
            Destination::CreatePluginTab(
                "Viewer".to_owned(),
                sample_spec("file_viewer", Some("Viewer")),
            ),
        )
        .await
        .expect("switch to second plugin tab")
        .expect("switched");
    plugin_active = tab_switched.active;
    let second_plugin_loc = plugin_active.location;
    assert!(plugin_active.is_plugin_pane());
    assert_ne!(second_plugin_loc.tab, plugin_loc.tab);

    // Plugin -> Terminal transition restores writer claim and pane_writer_view.
    let back_to_term = workspaces
        .switch(&plugin_active, Destination::Exact(term_loc))
        .await
        .expect("switch back to terminal")
        .expect("switched");
    let term_again = back_to_term.active;
    assert_eq!(term_again.location, term_loc);
    assert!(term_again.route.terminal_id.is_some());
    assert!(
        workspaces.clients().await.clients[0]
            .pane_writer_view
            .is_some()
    );

    // Closing the terminal switches seamlessly to the sibling plugin pane.
    let closed_term = workspaces
        .close(&term_again, CloseTarget::Pane(term_loc))
        .await
        .expect("close terminal");
    let Closed::Switched(switched_to_plugin) = closed_term else {
        panic!("expected switch to sibling plugin pane");
    };
    assert_eq!(switched_to_plugin.active.location, plugin_loc);
    assert!(switched_to_plugin.active.is_plugin_pane());

    // Closing the first plugin pane switches to the second plugin tab.
    let closed_plugin = workspaces
        .close(&switched_to_plugin.active, CloseTarget::Pane(plugin_loc))
        .await
        .expect("close first plugin pane");
    let Closed::Switched(switched_to_second) = closed_plugin else {
        panic!("expected switch to second plugin tab");
    };
    assert_eq!(switched_to_second.active.location, second_plugin_loc);

    workspaces.release(client_id).await;
    drop(term_again);
    drop(switched_to_plugin);
    drop(switched_to_second);
    drop(previews);
    workspaces.shutdown().await.expect("shutdown");
}

#[compio::test]
async fn two_clients_view_same_plugin_pane_without_writer_conflict() {
    let mut layout = Layout::empty_terminal();
    let ws_id = layout.primary().expect("primary").workspace;
    let plugin_loc = layout
        .add_plugin_tab(
            ws_id,
            "Code Reader".to_owned(),
            None,
            sample_spec("code_reader", Some("Code Reader")),
        )
        .expect("add plugin tab");
    let metadata = MetadataUpdates::in_memory(layout);
    let workspaces = Workspaces::new(metadata);

    let mut t1 = target(true, false);
    t1.workspace = Some(plugin_loc.workspace);
    t1.tab = Some(plugin_loc.tab);
    t1.pane = Some(plugin_loc.pane);
    let mut t2 = target(true, false);
    t2.workspace = Some(plugin_loc.workspace);
    t2.tab = Some(plugin_loc.tab);
    t2.pane = Some(plugin_loc.pane);

    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let a1 = workspaces.attach(c1, t1, None).await.expect("attach c1");
    let a2 = workspaces.attach(c2, t2, None).await.expect("attach c2");
    assert_eq!(a1.location, plugin_loc);
    assert_eq!(a2.location, plugin_loc);
    assert!(a1.is_plugin_pane());
    assert!(a2.is_plugin_pane());

    let clients = workspaces.clients().await.clients;
    assert_eq!(clients.len(), 2);
    assert!(clients.iter().all(|c| c.pane_writer_view.is_none()));

    // Snapshot validates cleanly with both clients viewing the plugin pane.
    let capture = workspaces.snapshot(false).await.expect("snapshot");
    let _ = capture;

    workspaces.release(c1).await;
    workspaces.release(c2).await;
    workspaces.shutdown().await.expect("shutdown");
}

#[compio::test]
async fn legacy_client_skips_plugin_panes_and_rejects_explicit_selection() {
    let mut layout = Layout::empty_terminal();
    let term_loc = layout.primary().expect("primary");
    let plugin_loc = layout
        .add_plugin_tab(
            term_loc.workspace,
            "Code Reader".to_owned(),
            None,
            sample_spec("code_reader", Some("Code Reader")),
        )
        .expect("add plugin tab");
    // Move plugin tab to index 0 so default locate hits it first.
    layout.workspaces[0].tabs.reverse();

    let metadata = MetadataUpdates::in_memory(layout);
    let workspaces = Workspaces::new(metadata);

    // Explicit attach to plugin pane by legacy client fails with UnsupportedCapability.
    let mut explicit = target(false, false);
    explicit.workspace = Some(plugin_loc.workspace);
    explicit.tab = Some(plugin_loc.tab);
    explicit.pane = Some(plugin_loc.pane);
    let err = workspaces
        .attach(Uuid::new_v4(), explicit, None)
        .await
        .err()
        .expect("legacy explicit attach must fail");
    assert!(matches!(err, AttachFailure::Fault(f) if f.code == "UnsupportedCapability"));

    // Default attach by legacy client skips the plugin tab and opens the terminal tab.
    let legacy_client = Uuid::new_v4();
    let active = workspaces
        .attach(legacy_client, target(false, true), None)
        .await
        .expect("legacy default attach skips plugin");
    assert_eq!(active.location, term_loc);

    // Explicit switch to plugin pane by legacy client fails with UnsupportedCapability.
    let err = workspaces
        .switch(&active, Destination::Exact(plugin_loc))
        .await
        .err()
        .expect("legacy switch must fail");
    assert_eq!(err.code, "UnsupportedCapability");

    workspaces.release(legacy_client).await;
    drop(active);
    workspaces.shutdown().await.expect("shutdown");
}

#[compio::test]
async fn plugin_pane_moves_across_workspaces_and_persists_skipping_auto_restore() {
    let dir = tempfile::tempdir_in(std::env::home_dir().expect("home dir")).expect("tempdir");
    let state_path = dir.path().join("state");
    let state_dir = corvid_protocol::unix::RuntimeDir::create_all(&state_path)
        .expect("create private state dir");
    let lock = state_dir.lock_storage().expect("state lock");
    let (view, metadata, writer_task) = metadata::start(state_dir, lock).expect("start metadata");

    let mut layout = metadata.layout();
    let ws1 = layout.primary().expect("primary").workspace;
    let ws2 = std::sync::Arc::make_mut(&mut layout)
        .add_workspace("Second".to_owned(), "Shell".to_owned())
        .expect("add workspace")
        .workspace;
    let plugin_loc = std::sync::Arc::make_mut(&mut layout)
        .add_plugin_tab(
            ws1,
            "Code Reader".to_owned(),
            Some("Reader".to_owned()),
            sample_spec("code_reader", Some("Reader")),
        )
        .expect("add plugin tab");
    metadata.update(layout);

    // Even if a stale program_resume record somehow pointed at plugin_loc, auto-restore skips it.
    metadata.observe_program_resume(
        plugin_loc,
        Some(SavedProgramResume {
            argv: vec!["/bin/true".to_owned()],
            cwd: None,
            cwd_required: false,
            owner_uid: None,
            reported_unix_secs: 1,
        }),
    );

    let workspaces = Workspaces::new(metadata.clone());
    let client = Uuid::new_v4();
    let mut t = target(true, true);
    t.workspace = Some(ws1);
    let active = workspaces.attach(client, t, None).await.expect("attach");
    workspaces
        .move_tab(&active, plugin_loc.tab, ws2)
        .await
        .expect("move plugin tab");
    let moved_loc = corvid_core::layout::Location {
        workspace: ws2,
        tab: plugin_loc.tab,
        pane: plugin_loc.pane,
    };
    assert!(metadata.layout().is_plugin_pane(moved_loc));

    workspaces
        .auto_restore_on_startup(crate::AutoRestorePolicy::Osc7577, view.clone())
        .await;
    let still_no_slot = workspaces
        .registry
        .request(move |registry| !registry.slots.contains_key(&moved_loc.pane))
        .await;
    assert!(still_no_slot, "auto-restore must skip plugin panes");

    // Flush to disk and reload state.json to confirm persistence.
    let mut flush_view = view;
    assert!(flush_view.wait_saved().await);
    workspaces.release(client).await;
    drop(active);
    workspaces.shutdown().await.expect("shutdown");
    drop(workspaces);
    drop(metadata);
    drop(flush_view);
    timeout(COMMAND_TIMEOUT, writer_task.finish())
        .await
        .expect("writer task timeout")
        .expect("writer task");

    let state_dir_2 =
        corvid_protocol::unix::RuntimeDir::open(&state_path).expect("reopen state dir");
    let lock_2 = state_dir_2.lock_storage().expect("relock");
    let (_view2, metadata2, writer_task2) =
        metadata::start(state_dir_2, lock_2).expect("restart metadata");
    let persisted = metadata2.layout().plugin_pane(moved_loc).cloned();
    assert_eq!(persisted, Some(sample_spec("code_reader", Some("Reader"))));
    drop(metadata2);
    drop(_view2);
    timeout(COMMAND_TIMEOUT, writer_task2.finish())
        .await
        .expect("writer task 2 timeout")
        .expect("writer task 2");
}

#[compio::test]
async fn tui_server_plugin_pane_wire_flow_renders_fallback_and_rejects_stale_input() {
    use compio::io::util::Splittable;
    use compio::net::UnixStream;
    use corvid_protocol::{CompioFrameReader, CompioFrameWriter};

    let (std_server, std_client) =
        std::os::unix::net::UnixStream::pair().expect("unix socket pair");
    std_server.set_nonblocking(true).expect("nonblocking");
    std_client.set_nonblocking(true).expect("nonblocking");
    let server_stream = UnixStream::from_std(std_server).expect("server stream");
    let client_stream = UnixStream::from_std(std_client).expect("client stream");
    let identity = crate::runtime::identity::Identity {
        host_id: Uuid::new_v4().to_string(),
        epoch: Uuid::new_v4().to_string(),
    };
    let metadata = MetadataUpdates::in_memory(Layout::empty_terminal());
    let workspaces = Workspaces::new(metadata.clone());
    let server_ws = workspaces.clone();
    let (done_tx, done_rx) = corvid_async::oneshot::channel();
    let server_task = crate::runtime::executor::spawn(async move {
        let res = crate::server::tui::serve(server_stream, &identity, &server_ws).await;
        let _ = done_tx.send(res);
    });

    let (read_half, write_half) = client_stream.split();
    let mut reader = CompioFrameReader::start(read_half, FrameRole::TuiOutput)
        .await
        .expect("start reader");
    let mut writer = CompioFrameWriter::start(write_half, FrameRole::TuiOutput)
        .await
        .expect("start writer");

    let greeting = hello(
        "hello-1".to_owned(),
        None,
        vec![
            CREATE_VIEW_CAPABILITY.to_owned(),
            CLOSE_VIEW_CAPABILITY.to_owned(),
            PLUGIN_PANES_CAPABILITY.to_owned(),
            "tabs.v1".to_owned(),
            "select_view.v1".to_owned(),
            "render.v1".to_owned(),
        ],
    );
    writer.envelope(&greeting).await.expect("send hello");
    let hello_env = reader
        .next_envelope()
        .await
        .expect("read hello result")
        .expect("envelope");
    let session = check_hello_result(&greeting, &hello_env, corvid_protocol::PeerRole::Tui)
        .expect("valid hello");

    async fn send_req<W: compio::io::AsyncWrite + Unpin>(
        writer: &mut CompioFrameWriter<W>,
        session: &corvid_protocol::Session,
        id: &str,
        body: Body,
    ) {
        let env = session.envelope(Some(id.to_owned()), body);
        writer.envelope(&env).await.expect("send request");
    }

    async fn next_structured<R: compio::io::AsyncRead + Unpin>(
        reader: &mut CompioFrameReader<R>,
    ) -> corvid_protocol::wire::Envelope {
        loop {
            match reader
                .next_frame()
                .await
                .expect("read frame")
                .expect("frame")
            {
                Frame::Structured(bytes) => {
                    return decode_envelope(&bytes).expect("decode envelope");
                }
                Frame::Render(_) => continue,
            }
        }
    }

    send_req(
        &mut writer,
        &session,
        "attach-1",
        Body::Attach(Attach {
            terminal_capabilities: vec![
                "legacy_vt.v1".to_owned(),
                "tabs.v1".to_owned(),
                CREATE_VIEW_CAPABILITY.to_owned(),
                CLOSE_VIEW_CAPABILITY.to_owned(),
                PLUGIN_PANES_CAPABILITY.to_owned(),
            ],
            requested_role: AttachRole::Writer as i32,
            viewport: Some(WireViewport {
                cols: 80,
                rows: 24,
                cell_width_px: None,
                cell_height_px: None,
            }),
            launch: Some(corvid_protocol::wire::LaunchCommand {
                argv: vec![b"/bin/sleep".to_vec(), b"30".to_vec()],
                cwd: None,
            }),
            ..Default::default()
        }),
    )
    .await;
    let attached = match next_structured(&mut reader).await.body {
        Some(Body::Attached(attached)) => attached,
        other => panic!("expected Attached, got {other:?}"),
    };
    let old_term_route: RouteToken = attached.route_token.expect("old route token");
    assert!(!old_term_route.terminal_id.is_empty());

    // Create a split plugin pane via CreateView.plugin_pane.
    send_req(
        &mut writer,
        &session,
        "create-plugin-1",
        Body::CreateView(CreateView {
            expected_view_revision: Some(old_term_route.view_revision),
            target: Some(corvid_protocol::wire::create_view::Target::SplitAxis(
                SplitAxis::Horizontal as i32,
            )),
            launch: None,
            plugin_pane: Some(PluginPaneCreate {
                plugin_id: "corvid.code-reader".to_owned(),
                view_kind: "code_reader".to_owned(),
                title: Some("Code Reader".to_owned()),
                state_json: Some(r#"{"path":"README.md"}"#.to_owned()),
            }),
            split_before: false,
        }),
    )
    .await;
    let view_changed = match next_structured(&mut reader).await.body {
        Some(Body::ViewChanged(vc)) => vc,
        other => panic!("expected ViewChanged, got {other:?}"),
    };
    let plugin_route = view_changed.route_token.expect("plugin route token");
    let plugin_sel: ViewSelection = view_changed.selection.expect("plugin selection");
    assert!(plugin_route.terminal_id.is_empty());

    // Read frames until we observe the TUI fallback placeholder render.
    let mut saw_placeholder = false;
    timeout(Duration::from_secs(5), async {
        while !saw_placeholder {
            if let Frame::Render(render) = reader
                .next_frame()
                .await
                .expect("read frame")
                .expect("frame")
            {
                let text = String::from_utf8_lossy(&render.ansi);
                if text.contains("Code Reader") && text.contains("rendered in Corvid Desktop") {
                    saw_placeholder = true;
                }
            }
        }
    })
    .await
    .expect("expected TUI fallback placeholder render frame");

    // Stale InputChunk targeting the retired terminal route must be rejected.
    send_req(
        &mut writer,
        &session,
        "stale-input-1",
        Body::InputChunk(InputChunk {
            route_token: Some(old_term_route),
            input_sequence: 1,
            data: b"echo pwn".to_vec(),
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::Error(err)) => assert_eq!(err.code, "StaleRoute"),
        other => panic!("expected StaleRoute error, got {other:?}"),
    }

    // UpdatePluginPane succeeds.
    send_req(
        &mut writer,
        &session,
        "update-plugin-1",
        Body::UpdatePluginPane(UpdatePluginPane {
            expected_view_revision: Some(plugin_route.view_revision),
            location: Some(plugin_sel.clone()),
            title: Some("New Title".to_owned()),
            state_json: Some(r#"{"path":"AGENTS.md"}"#.to_owned()),
            clear_title: false,
            clear_state_json: false,
            status_summary: Some("Reading AGENTS.md".to_owned()),
            clear_status_summary: false,
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::PluginPaneUpdated(_)) => {}
        other => panic!("expected PluginPaneUpdated, got {other:?}"),
    }
    assert_eq!(
        metadata
            .layout()
            .plugin_pane(corvid_core::layout::Location {
                workspace: Uuid::parse_str(&plugin_sel.workspace_id).unwrap(),
                tab: Uuid::parse_str(&plugin_sel.tab_id).unwrap(),
                pane: Uuid::parse_str(&plugin_sel.pane_id).unwrap(),
            })
            .and_then(|s| s.status_summary.as_deref()),
        Some("Reading AGENTS.md")
    );

    // SetTabAutoTitle sets tab auto_name and keeps owner pane.
    send_req(
        &mut writer,
        &session,
        "auto-title-1",
        Body::SetTabAutoTitle(SetTabAutoTitle {
            expected_view_revision: Some(plugin_route.view_revision),
            location: Some(plugin_sel.clone()),
            title: Some("Read: PR #1094 · fix".to_owned()),
            clear: false,
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::TabAutoTitleUpdated(_)) => {}
        other => panic!("expected TabAutoTitleUpdated, got {other:?}"),
    }
    let current_tab = &metadata.layout().workspaces[0].tabs[0];
    assert_eq!(
        current_tab.auto_name.as_deref(),
        Some("Read: PR #1094 · fix")
    );
    assert_eq!(
        current_tab.auto_name_owner,
        Some(Uuid::parse_str(&plugin_sel.pane_id).unwrap())
    );

    // RearrangeTabPanes supports FlipSplitAxis, SwapPanes, and MovePane.
    send_req(
        &mut writer,
        &session,
        "flip-axis-1",
        Body::RearrangeTabPanes(RearrangeTabPanes {
            expected_view_revision: Some(plugin_route.view_revision),
            workspace_id: plugin_sel.workspace_id.clone(),
            tab_id: plugin_sel.tab_id.clone(),
            operation: Some(
                corvid_protocol::wire::rearrange_tab_panes::Operation::FlipSplitAxis(
                    FlipSplitAxis {
                        pane_id: plugin_sel.pane_id.clone(),
                    },
                ),
            ),
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::TabPanesRearranged(_)) => {}
        other => panic!("expected TabPanesRearranged for flip, got {other:?}"),
    }
    assert!(matches!(
        metadata.layout().workspaces[0].tabs[0].root,
        corvid_core::layout::Node::Split {
            axis: Axis::Vertical,
            ..
        }
    ));

    let other_pane_id = metadata
        .layout()
        .panes(
            Uuid::parse_str(&plugin_sel.workspace_id).unwrap(),
            Uuid::parse_str(&plugin_sel.tab_id).unwrap(),
        )
        .into_iter()
        .find(|loc| loc.pane.to_string() != plugin_sel.pane_id)
        .unwrap()
        .pane
        .to_string();
    send_req(
        &mut writer,
        &session,
        "swap-panes-1",
        Body::RearrangeTabPanes(RearrangeTabPanes {
            expected_view_revision: Some(plugin_route.view_revision),
            workspace_id: plugin_sel.workspace_id.clone(),
            tab_id: plugin_sel.tab_id.clone(),
            operation: Some(
                corvid_protocol::wire::rearrange_tab_panes::Operation::SwapPanes(SwapTabPanes {
                    pane_a_id: plugin_sel.pane_id.clone(),
                    pane_b_id: other_pane_id.clone(),
                }),
            ),
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::TabPanesRearranged(_)) => {}
        other => panic!("expected TabPanesRearranged for swap, got {other:?}"),
    }

    send_req(
        &mut writer,
        &session,
        "move-pane-1",
        Body::RearrangeTabPanes(RearrangeTabPanes {
            expected_view_revision: Some(plugin_route.view_revision),
            workspace_id: plugin_sel.workspace_id.clone(),
            tab_id: plugin_sel.tab_id.clone(),
            operation: Some(
                corvid_protocol::wire::rearrange_tab_panes::Operation::MovePane(MoveTabPane {
                    source_pane_id: plugin_sel.pane_id.clone(),
                    target_pane_id: other_pane_id,
                    edge: PaneArrangeEdge::Right as i32,
                }),
            ),
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::TabPanesRearranged(_)) => {}
        other => panic!("expected TabPanesRearranged for move, got {other:?}"),
    }
    assert!(matches!(
        metadata.layout().workspaces[0].tabs[0].root,
        corvid_core::layout::Node::Split {
            axis: Axis::Horizontal,
            ..
        }
    ));

    // Ctrl+] q detaches cleanly from the plugin pane.
    send_req(
        &mut writer,
        &session,
        "detach-key-1",
        Body::InputChunk(InputChunk {
            route_token: Some(plugin_route),
            input_sequence: 2,
            data: vec![KEY_LEADER, b'q'],
        }),
    )
    .await;
    match next_structured(&mut reader).await.body {
        Some(Body::Detach(_)) => {}
        other => panic!("expected Detach, got {other:?}"),
    }

    server_task.finish().await.expect("server task");
    done_rx.await.expect("serve result").expect("serve ok");
    workspaces.shutdown().await.expect("shutdown");
}

#[compio::test]
async fn daemon_open_plugin_pane_opens_non_active_workspace_without_moving_attached_client() {
    use super::OpenPluginPaneSpec;

    let mut layout = Layout::empty_terminal();
    let ws1_primary = layout.primary().unwrap();
    let ws2_loc = layout
        .add_workspace("Background".into(), "bg".into())
        .expect("add second workspace");
    let ws2_id = ws2_loc.workspace;
    let ws2_primary = ws2_loc.pane;

    let metadata = MetadataUpdates::in_memory(layout);
    let workspaces = Workspaces::new(metadata.clone());
    let client_id = Uuid::new_v4();
    let active_ws1 = workspaces
        .attach(client_id, target(true, true), None)
        .await
        .expect("attach to ws1");
    assert_eq!(active_ws1.location.workspace, ws1_primary.workspace);

    // Open a Code Reader pane in non-active Workspace 2 via daemon-authoritative RPC.
    let opened = workspaces
        .open_plugin_pane(OpenPluginPaneSpec {
            plugin_id: "corvid.code-reader".to_owned(),
            view_kind: "code_reader".to_owned(),
            title: Some("Code Reader · lib.rs".to_owned()),
            state_json: Some(r#"{"path":"src/lib.rs"}"#.to_owned()),
            workspace_id: ws2_id,
            source_pane_id: Some(ws2_primary),
            target: corvid_protocol::wire::PaneOpenTarget::ReuseOrSplit,
            split_axis: Axis::Horizontal,
        })
        .await
        .expect("open plugin pane in background workspace");
    assert_eq!(opened.workspace, ws2_id);
    assert_ne!(opened.pane, ws2_primary);

    // Attached client in Workspace 1 keeps its active selection/writer view untouched.
    let clients = workspaces.clients().await.clients;
    assert_eq!(clients.len(), 1);
    let view = clients[0].pane_writer_view.as_ref().expect("writer view");
    let sel = view.selection.as_ref().expect("writer selection");
    assert_eq!(sel.workspace_id, ws1_primary.workspace.to_string());
    assert_eq!(sel.pane_id, ws1_primary.pane.to_string());

    // Calling ReuseOrSplit again on Workspace 2 reuses the same pane and updates state_json.
    let reused = workspaces
        .open_plugin_pane(OpenPluginPaneSpec {
            plugin_id: "corvid.code-reader".to_owned(),
            view_kind: "code_reader".to_owned(),
            title: Some("Code Reader · main.rs".to_owned()),
            state_json: Some(r#"{"path":"src/main.rs"}"#.to_owned()),
            workspace_id: ws2_id,
            source_pane_id: Some(ws2_primary),
            target: corvid_protocol::wire::PaneOpenTarget::ReuseOrSplit,
            split_axis: Axis::Horizontal,
        })
        .await
        .expect("reuse plugin pane in background workspace");
    assert_eq!(reused, opened);
    let spec = metadata
        .layout()
        .plugin_pane(reused)
        .cloned()
        .expect("plugin pane persisted");
    assert_eq!(spec.title.as_deref(), Some("Code Reader · main.rs"));
    assert_eq!(
        spec.state_json.as_deref(),
        Some(r#"{"path":"src/main.rs"}"#)
    );

    drop(active_ws1);
    workspaces.release(client_id).await;
    workspaces.shutdown().await.expect("shutdown");
}

#[compio::test]
async fn daemon_open_plugin_pane_blocking_works_with_zero_attached_clients() {
    use super::OpenPluginPaneSpec;

    let layout = Layout::empty_terminal();
    let ws_id = layout.primary().unwrap().workspace;
    let metadata = MetadataUpdates::in_memory(layout);
    let workspaces = Workspaces::new(metadata.clone());

    let ws_bg = workspaces.clone();
    let opened = crate::runtime::executor::blocking(move || {
        ws_bg
            .open_plugin_pane_blocking(OpenPluginPaneSpec {
                plugin_id: "corvid.code-reader".to_owned(),
                view_kind: "code_reader".to_owned(),
                title: Some("Code Reader".to_owned()),
                state_json: None,
                workspace_id: ws_id,
                source_pane_id: None,
                target: corvid_protocol::wire::PaneOpenTarget::NewTab,
                split_axis: Axis::Horizontal,
            })
            .expect("open plugin pane with zero clients")
    })
    .await
    .unwrap();

    assert!(metadata.layout().is_plugin_pane(opened));
    workspaces.shutdown().await.expect("shutdown");
}
