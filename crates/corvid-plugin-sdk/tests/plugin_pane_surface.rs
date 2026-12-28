use std::sync::Arc;
use std::time::Duration;

use corvid_extension_host::discovery::discover_in_dirs;
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::server::{
    ExtensionHostEvent, ExtensionHostMediator, ExtensionServer, ExtensionServerHandle,
};
use corvid_extension_host::{HostSurfaceShm, PluginPermission};
use corvid_plugin_sdk::pane::{
    PANE_MOD_CTRL, PaneCursorShape, PaneHostEvent, PaneInput, PaneOpenTarget, PanePixelRect,
    PanePointerButton, PanePointerKind, PaneSurface, PresentOptions,
};
use corvid_plugin_sdk::{HostClient, HostEvent, OpenPluginPaneRequest};
use corvid_protocol::wire::pane_host_request::Action as WireHostAction;
use corvid_protocol::wire::pane_input_event::Kind as WireInputKind;
use corvid_protocol::wire::{
    AttachPluginPane, ConfigurePaneSurface, OpenPluginPane, PaneFrameAck, PaneImeCommitEvent,
    PaneImePreeditEvent, PaneInputEvent, PaneKeyEvent, PanePointerButton as WirePointerButton,
    PanePointerEvent, PanePointerKind as WirePointerKind, PaneResizeEvent, PaneScrollEvent,
    PaneSurfaceTransport, PaneThemePalette, PluginPaneOpened, WorkspaceGitQueryRequest,
    WorkspaceGitQueryResponse, WorkspaceListDirRequest, WorkspaceListDirResponse,
    WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

fn sample_pane_manifest_json() -> &'static str {
    r#"{
        "schema_version": 1,
        "id": "corvid.code-reader",
        "name": "Code Reader",
        "version": "0.23.3",
        "publisher": "corvid",
        "trust": "bundled",
        "kind": ["pane"],
        "min_corvid_version": "0.15.0",
        "entrypoint": {
            "unix": "corvid-code-reader",
            "windows": "corvid-code-reader.exe"
        },
        "permissions": [
            "ui.pane",
            "read.workspace_files"
        ],
        "contributions": {
            "panes": [
                { "view_kind": "code_reader", "title": "Code Reader", "icon": "book-open" },
                { "view_kind": "file_viewer", "title": "File Viewer", "icon": "file-code" }
            ]
        }
    }"#
}

struct TestPaneMediator {
    host_id: Uuid,
    opened_pane_id: Uuid,
    opened_tab_id: Uuid,
    opened_workspace_id: Uuid,
}

impl ExtensionHostMediator for TestPaneMediator {
    fn open_plugin_pane(
        &self,
        plugin_id: &str,
        req: OpenPluginPane,
    ) -> Result<PluginPaneOpened, ProtocolFault> {
        assert_eq!(plugin_id, "corvid.code-reader");
        assert_eq!(req.view_kind, "code_reader");
        Ok(PluginPaneOpened {
            pane_id: self.opened_pane_id.to_string(),
            tab_id: self.opened_tab_id.to_string(),
            workspace_id: self.opened_workspace_id.to_string(),
            host_id: self.host_id.to_string(),
        })
    }

    fn workspace_read_file(
        &self,
        _req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
        unreachable!()
    }

    fn workspace_list_dir(
        &self,
        _req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
        unreachable!()
    }

    fn workspace_git_query(
        &self,
        _req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
        unreachable!()
    }
}

async fn next_host_event_matching<T>(
    events: &async_channel::Receiver<ExtensionHostEvent>,
    mut map: impl FnMut(ExtensionHostEvent) -> Option<T>,
) -> T {
    compio::time::timeout(COMMAND_TIMEOUT, async {
        loop {
            let ev = events.recv().await.expect("extension host events open");
            if let Some(matched) = map(ev) {
                return matched;
            }
        }
    })
    .await
    .expect("timed out waiting for ExtensionHostEvent")
}

async fn send_input_and_recv(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    rx: &corvid_plugin_sdk::HostEventReceiver,
    instance_id: Uuid,
    kind: WireInputKind,
) -> PaneInput {
    handle
        .send_pane_input(
            plugin_id,
            PaneInputEvent {
                instance_id: instance_id.to_string(),
                kind: Some(kind),
            },
        )
        .expect("send pane input");
    loop {
        let ev = rx.next_async().await.expect("sdk event channel open");
        if let HostEvent::Pane(PaneHostEvent::Input {
            instance_id: got_id,
            event,
        }) = ev
        {
            assert_eq!(got_id, instance_id);
            return event;
        }
    }
}

#[compio::test]
async fn offscreen_plugin_pane_surface_e2e_double_buffer_dirty_rects_and_ime() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("code-reader");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.json"), sample_pane_manifest_json()).unwrap();

    let runtime = dir.path().join("ext-run");
    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[dir.path().join("plugins")], &[]));
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, handle, events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();

    let expected_pane_id = Uuid::new_v4();
    let expected_tab_id = Uuid::new_v4();
    let expected_ws_id = Uuid::new_v4();
    handle.set_mediator(Arc::new(TestPaneMediator {
        host_id,
        opened_pane_id: expected_pane_id,
        opened_tab_id: expected_tab_id,
        opened_workspace_id: expected_ws_id,
    }));

    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_task =
        compio::runtime::spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let runtime_for_connect = runtime.clone();
    let (client, rx) = compio::runtime::spawn_blocking(move || {
        HostClient::connect(
            &runtime_for_connect,
            "corvid.code-reader",
            "0.23.3",
            &[
                PluginPermission::UiPane,
                PluginPermission::ReadWorkspaceFiles,
            ],
        )
    })
    .await
    .unwrap()
    .expect("sdk connect");
    assert!(client.supports_plugin_panes());
    assert!(
        client
            .granted_permissions()
            .contains(&PluginPermission::UiPane)
    );

    next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PluginConnected { plugin_id, .. }
            if plugin_id == "corvid.code-reader" =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // 1. OpenPluginPane RPC works for contributed view_kind and rejects unknown view_kind.
    let opened = client
        .open_plugin_pane_async(OpenPluginPaneRequest {
            view_kind: "code_reader".into(),
            title: Some("Code Reader".into()),
            state_json: Some(r#"{"topic":"osc7577"}"#.into()),
            target: PaneOpenTarget::SplitVertical,
            host_id: Some(host_id),
            workspace_id: Some(expected_ws_id),
            focus: true,
            source_pane_id: None,
            target_plugin_id: None,
        })
        .await
        .expect("open_plugin_pane succeeds");
    assert_eq!(opened.pane_id, expected_pane_id);
    assert_eq!(opened.tab_id, expected_tab_id);
    assert_eq!(opened.workspace_id, expected_ws_id);

    let err = client
        .open_plugin_pane_async(OpenPluginPaneRequest {
            view_kind: "undeclared_view".into(),
            title: None,
            state_json: None,
            target: PaneOpenTarget::NewTab,
            host_id: None,
            workspace_id: None,
            focus: false,
            source_pane_id: None,
            target_plugin_id: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        corvid_plugin_sdk::SdkError::InvalidArgument(_)
    ));

    // 2. Host attaches pane instance and sends initial ConfigurePaneSurface (generation 1, 16x12).
    let instance_id = Uuid::new_v4();
    handle
        .attach_plugin_pane(
            "corvid.code-reader",
            AttachPluginPane {
                instance_id: instance_id.to_string(),
                host_id: host_id.to_string(),
                workspace_id: expected_ws_id.to_string(),
                tab_id: expected_tab_id.to_string(),
                pane_id: expected_pane_id.to_string(),
                view_kind: "code_reader".into(),
                title: Some("Code Reader".into()),
                state_json: Some(r#"{"topic":"osc7577"}"#.into()),
                theme: Some(PaneThemePalette {
                    background_rgb: 0x18181b,
                    surface_rgb: 0x27272a,
                    foreground_rgb: 0xf4f4f5,
                    muted_rgb: 0xa1a1aa,
                    accent_rgb: 0x38bdf8,
                    border_rgb: 0x3f3f46,
                    dark: true,
                }),
                width_px: 16,
                height_px: 12,
                scale_factor: 2.0,
            },
        )
        .expect("attach plugin pane");

    match rx.next_async().await.unwrap() {
        HostEvent::Pane(PaneHostEvent::Attached(info)) => {
            assert_eq!(info.instance_id, instance_id);
            assert_eq!(info.view_kind, "code_reader");
            assert_eq!(info.width_px, 16);
            assert_eq!(info.height_px, 12);
            assert!(info.theme.dark);
        }
        other => panic!("expected Attached, got {other:?}"),
    }

    let mut host_shm_1 = HostSurfaceShm::create(16, 12).expect("host shm 16x12");
    let layout_1 = host_shm_1.layout();
    handle
        .configure_pane_surface(
            "corvid.code-reader",
            ConfigurePaneSurface {
                instance_id: instance_id.to_string(),
                generation: 1,
                transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
                width_px: layout_1.width_px,
                height_px: layout_1.height_px,
                scale_factor: 2.0,
                shm_name: host_shm_1.shm_name().to_owned(),
                stride_bytes: layout_1.stride_bytes,
                slot0_offset: layout_1.slot0_offset,
                slot1_offset: layout_1.slot1_offset,
                total_bytes: layout_1.total_bytes as u64,
            },
        )
        .expect("configure surface gen 1");

    let cfg_1 = match rx.next_async().await.unwrap() {
        HostEvent::Pane(PaneHostEvent::ConfigureSurface(cfg)) => cfg,
        other => panic!("expected ConfigureSurface, got {other:?}"),
    };
    let mut surface = PaneSurface::new(instance_id);
    surface
        .on_configure_async(&client, cfg_1)
        .await
        .expect("attach surface SHM gen 1");

    next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneSurfaceAttached {
            instance_id: got_id,
            generation: 1,
            ..
        } if got_id == instance_id => Some(()),
        _ => None,
    })
    .await;
    host_shm_1.unlink_name();

    // 3. Software paint full frame into slot 0 and present.
    surface.back_buffer_mut().unwrap().fill(0x2A);
    let f1 = surface
        .present_async(
            &client,
            PresentOptions {
                dirty_rects: Vec::new(),
                cursor_shape: PaneCursorShape::Text,
                ime_cursor_rect: Some(PanePixelRect {
                    x: 2,
                    y: 3,
                    width: 2,
                    height: 4,
                }),
                status_summary: Some("src/lib.rs:42 · Step 1/4".into()),
            },
        )
        .await
        .expect("present frame 1");
    assert_eq!(f1, 1);
    assert!(!surface.can_present());

    // Un-acked present fails pacing guard cleanly.
    assert!(
        surface
            .present_async(&client, PresentOptions::default())
            .await
            .is_err()
    );

    let presented_1 = next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneFramePresented { frame, .. } => Some(frame),
        _ => None,
    })
    .await;
    assert_eq!(presented_1.slot, 0);
    assert_eq!(presented_1.frame_id, 1);
    assert_eq!(
        presented_1.status_summary.as_deref(),
        Some("src/lib.rs:42 · Step 1/4")
    );

    let mut host_staging = vec![0u8; layout_1.slot_bytes];
    host_shm_1
        .read_dirty_rects(
            presented_1.slot,
            &presented_1.dirty_rects,
            &mut host_staging,
        )
        .expect("read frame 1");
    assert!(host_staging.iter().all(|&b| b == 0x2A));

    // Host acknowledges frame 1 -> plugin receives FrameAck and paints dirty_rect on slot 1.
    handle.ack_pane_frame(
        "corvid.code-reader",
        PaneFrameAck {
            instance_id: instance_id.to_string(),
            generation: 1,
            frame_id: 1,
            released_slot: 0,
        },
    );
    match rx.next_async().await.unwrap() {
        HostEvent::Pane(PaneHostEvent::FrameAck {
            frame_id: 1,
            released_slot: 0,
            ..
        }) => surface.on_frame_ack(1, 1, 0),
        other => panic!("expected FrameAck, got {other:?}"),
    }
    assert!(surface.can_present());

    {
        let back = surface.back_buffer_mut().unwrap();
        back.fill(0x2A);
        let stride = layout_1.stride_bytes as usize;
        for y in 2..6usize {
            let start = y * stride + 4 * 4;
            back[start..start + 4 * 4].fill(0xCD);
        }
    }
    let dirty = PanePixelRect {
        x: 4,
        y: 2,
        width: 4,
        height: 4,
    };
    let f2 = surface
        .present_async(
            &client,
            PresentOptions {
                dirty_rects: vec![dirty],
                ..Default::default()
            },
        )
        .await
        .expect("present frame 2");
    assert_eq!(f2, 2);

    let presented_2 = next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneFramePresented { frame, .. } => Some(frame),
        _ => None,
    })
    .await;
    assert_eq!(presented_2.slot, 1);
    host_shm_1
        .read_dirty_rects(
            presented_2.slot,
            &presented_2.dirty_rects,
            &mut host_staging,
        )
        .expect("read dirty rects frame 2");
    for y in 0..12usize {
        for x in 0..16usize {
            let idx = y * layout_1.stride_bytes as usize + x * 4;
            let expected = if (2..6).contains(&y) && (4..8).contains(&x) {
                0xCD
            } else {
                0x2A
            };
            assert_eq!(&host_staging[idx..idx + 4], &[expected; 4]);
        }
    }

    // 4. Input & Korean IME forwarding + resize generation 2.
    let ptr = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::Pointer(PanePointerEvent {
            kind: WirePointerKind::Down as i32,
            button: WirePointerButton::Left as i32,
            x: 10.5,
            y: 22.0,
            modifiers: PANE_MOD_CTRL,
            click_count: 1,
        }),
    )
    .await;
    assert!(matches!(
        ptr,
        PaneInput::Pointer {
            kind: PanePointerKind::Down,
            button: PanePointerButton::Left,
            click_count: 1,
            ..
        }
    ));

    let preedit = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::ImePreedit(PaneImePreeditEvent {
            text: "ㅎ".into(),
            cursor_start: 1,
            cursor_end: 1,
        }),
    )
    .await;
    assert_eq!(
        preedit,
        PaneInput::ImePreedit {
            text: "ㅎ".into(),
            cursor_start: 1,
            cursor_end: 1,
        }
    );

    let commit = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::ImeCommit(PaneImeCommitEvent { text: "한".into() }),
    )
    .await;
    assert_eq!(commit, PaneInput::ImeCommit { text: "한".into() });

    let key = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::Key(PaneKeyEvent {
            pressed: true,
            repeat: false,
            key: "enter".into(),
            text: Some("\r".into()),
            modifiers: 0,
        }),
    )
    .await;
    assert!(matches!(key, PaneInput::Key { pressed: true, .. }));

    let scroll = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::Scroll(PaneScrollEvent {
            delta_x: 0.0,
            delta_y: -36.0,
            x: 10.0,
            y: 12.0,
            modifiers: 0,
            pixel_delta: true,
        }),
    )
    .await;
    assert!(matches!(
        scroll,
        PaneInput::Scroll {
            pixel_delta: true,
            ..
        }
    ));

    let resize = send_input_and_recv(
        &handle,
        "corvid.code-reader",
        &rx,
        instance_id,
        WireInputKind::Resize(PaneResizeEvent {
            width_px: 24,
            height_px: 20,
            scale_factor: 2.0,
        }),
    )
    .await;
    assert_eq!(
        resize,
        PaneInput::Resize {
            width_px: 24,
            height_px: 20,
            scale_factor: 2.0,
        }
    );

    // Resize transitions surface to generation 2; stale generation 1 frame must be rejected.
    let mut host_shm_2 = HostSurfaceShm::create(24, 20).expect("host shm 24x20");
    let layout_2 = host_shm_2.layout();
    handle
        .configure_pane_surface(
            "corvid.code-reader",
            ConfigurePaneSurface {
                instance_id: instance_id.to_string(),
                generation: 2,
                transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
                width_px: layout_2.width_px,
                height_px: layout_2.height_px,
                scale_factor: 2.0,
                shm_name: host_shm_2.shm_name().to_owned(),
                stride_bytes: layout_2.stride_bytes,
                slot0_offset: layout_2.slot0_offset,
                slot1_offset: layout_2.slot1_offset,
                total_bytes: layout_2.total_bytes as u64,
            },
        )
        .expect("configure gen 2");
    assert!(
        client
            .present_pane_frame_async(instance_id, 1, 0, 99, PresentOptions::default())
            .await
            .is_err(),
        "stale generation 1 frame must fail after generation 2 configure"
    );

    let cfg_2 = match rx.next_async().await.unwrap() {
        HostEvent::Pane(PaneHostEvent::ConfigureSurface(cfg)) => cfg,
        other => panic!("expected ConfigureSurface gen 2, got {other:?}"),
    };
    surface.on_configure_async(&client, cfg_2).await.unwrap();
    host_shm_2.unlink_name();

    surface.back_buffer_mut().unwrap().fill(0x77);
    surface
        .present_async(&client, PresentOptions::default())
        .await
        .expect("present gen 2");
    let presented_gen2 = next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneFramePresented { frame, .. } if frame.generation == 2 => {
            Some(frame)
        }
        _ => None,
    })
    .await;
    let mut staging_2 = vec![0u8; layout_2.slot_bytes];
    host_shm_2
        .read_slot(presented_gen2.slot, &mut staging_2)
        .unwrap();
    assert!(staging_2.iter().all(|&b| b == 0x77));

    // 5. Host action requests (clipboard & meta update) + Detach.
    client
        .set_pane_clipboard_async(instance_id, "src/lib.rs:42".into())
        .await
        .expect("set clipboard");
    let clip_req = next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneHostActionRequested { request, .. } => Some(request),
        _ => None,
    })
    .await;
    assert!(matches!(
        clip_req.action,
        Some(WireHostAction::SetClipboard(_))
    ));

    client
        .update_pane_meta_async(
            instance_id,
            Some(Some("Reader: osc7577".into())),
            None,
            Some(Some("Step 2/4".into())),
        )
        .await
        .expect("update pane meta");
    let meta_req = next_host_event_matching(&events, |ev| match ev {
        ExtensionHostEvent::PaneHostActionRequested { request, .. } => Some(request),
        _ => None,
    })
    .await;
    assert!(matches!(
        meta_req.action,
        Some(WireHostAction::UpdateMeta(_))
    ));

    handle.detach_plugin_pane("corvid.code-reader", instance_id);
    match rx.next_async().await.unwrap() {
        HostEvent::Pane(PaneHostEvent::Detached { instance_id: got }) => {
            assert_eq!(got, instance_id);
        }
        other => panic!("expected Detached, got {other:?}"),
    }

    drop(client);
    drop(rx);
    let _ = stop_tx.try_send(());
    compio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server shutdown timeout")
        .expect("server task")
        .expect("server ok");
}
