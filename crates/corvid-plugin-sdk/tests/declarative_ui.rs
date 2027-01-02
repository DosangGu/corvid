use corvid_extension_host::PluginPermission;
use corvid_extension_host::discovery::discover_in_dirs;
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::server::{ExtensionHostEvent, ExtensionServer};
use corvid_plugin_sdk::pane::PaneHostEvent;
use corvid_plugin_sdk::ui::{
    AlignToken, ButtonVariant, CodeAnnotation, CodeLine, CodeLineHighlight, CodeSpan, MenuAction,
    SpaceToken, SyntaxTokenKind, TextStyleToken, ToneToken, TreeNode, UiAction, UiNode, UiTree,
};
use corvid_plugin_sdk::{HostClient, HostEvent, SdkError};
use corvid_protocol::wire::AttachPluginPane;
use uuid::Uuid;

fn sample_declarative_manifest(id: &str, permissions_json: &str) -> String {
    format!(
        r#"{{
            "schema_version": 1,
            "id": "{id}",
            "name": "Declarative Demo",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "bundled",
            "kind": ["pane"],
            "min_corvid_version": "0.26.0",
            "entrypoint": {{
                "unix": "corvid-demo",
                "windows": "corvid-demo.exe"
            }},
            "permissions": [{permissions_json}],
            "contributions": {{
                "panes": [
                    {{ "view_kind": "demo_view", "title": "Demo View", "icon": "book-open" }}
                ]
            }}
        }}"#
    )
}

#[test]
fn declarative_ui_tree_round_trips_and_enforces_revision_bounds_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let demo_dir = plugins_dir.join("demo");
    let no_pane_dir = plugins_dir.join("no-pane");
    std::fs::create_dir_all(&demo_dir).unwrap();
    std::fs::create_dir_all(&no_pane_dir).unwrap();
    std::fs::write(
        demo_dir.join("plugin.json"),
        sample_declarative_manifest("corvid.demo", r#""ui.pane""#),
    )
    .unwrap();
    std::fs::write(demo_dir.join("corvid-demo"), b"x").unwrap();
    std::fs::write(demo_dir.join("corvid-demo.exe"), b"x").unwrap();
    std::fs::write(
        no_pane_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.no-pane",
            "name": "No Pane",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "bundled",
            "kind": ["background-service"],
            "min_corvid_version": "0.26.0",
            "entrypoint": {
                "unix": "corvid-demo",
                "windows": "corvid-demo.exe"
            },
            "permissions": []
        }"#,
    )
    .unwrap();
    std::fs::write(no_pane_dir.join("corvid-demo"), b"x").unwrap();
    std::fs::write(no_pane_dir.join("corvid-demo.exe"), b"x").unwrap();

    let discovered = discover_in_dirs(&[plugins_dir], &[]);
    let registry = ExtensionRegistry::from_discovered(discovered);
    let runtime_dir = dir.path().join("ext");
    let (server, handle, events_rx) =
        ExtensionServer::new(&runtime_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();

    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let (client, client_events) = HostClient::connect(
        &runtime_dir,
        "corvid.demo",
        "0.1.0",
        &[PluginPermission::UiPane],
    )
    .unwrap();

    // Wait for PluginConnected on server.
    loop {
        match events_rx.recv_blocking().unwrap() {
            ExtensionHostEvent::PluginConnected { plugin_id, .. } if plugin_id == "corvid.demo" => {
                break;
            }
            _ => {}
        }
    }

    let instance_id = Uuid::new_v4();
    handle
        .attach_plugin_pane(
            "corvid.demo",
            AttachPluginPane {
                instance_id: instance_id.to_string(),
                host_id: Uuid::new_v4().to_string(),
                workspace_id: Uuid::new_v4().to_string(),
                tab_id: Uuid::new_v4().to_string(),
                pane_id: Uuid::new_v4().to_string(),
                view_kind: "demo_view".into(),
                title: Some("Demo View".into()),
                state_json: None,
                theme: None,
                width_px: 800,
                height_px: 600,
                scale_factor: 1.0,
            },
        )
        .unwrap();

    match client_events.next() {
        Some(HostEvent::Pane(PaneHostEvent::Attached(info))) => {
            assert_eq!(info.instance_id, instance_id);
        }
        other => panic!("expected Attached event, got {other:?}"),
    }

    let tree = UiTree {
        root: UiNode::column(
            vec![
                UiNode::header_bar(
                    "Demo",
                    Some("hybrid".into()),
                    vec![UiNode::button("refresh", "Refresh", ButtonVariant::Primary)],
                ),
                UiNode::split(
                    300,
                    true,
                    UiNode::tree(
                        "nav",
                        vec![TreeNode {
                            id: "root".into(),
                            label: "src".into(),
                            icon: None,
                            badge: None,
                            expanded: true,
                            selected: true,
                            children: Vec::new(),
                        }],
                        Some("nav-vp".into()),
                    ),
                    UiNode::code_view(
                        Some("rust".into()),
                        1,
                        vec![CodeLine {
                            number: 1,
                            text: "fn main() {}".into(),
                            spans: vec![CodeSpan {
                                start: 0,
                                end: 2,
                                kind: SyntaxTokenKind::Keyword,
                            }],
                        }],
                        vec![CodeLineHighlight {
                            line: 1,
                            tone: ToneToken::Accent,
                        }],
                        vec![CodeAnnotation {
                            line: 1,
                            text: "entry".into(),
                            tone: ToneToken::Muted,
                        }],
                        Some("line-click".into()),
                    ),
                ),
                UiNode::card(
                    "card-1",
                    "Agent",
                    Some("ready".into()),
                    ToneToken::Success,
                    vec![UiNode::text("ok", TextStyleToken::Body, ToneToken::Default)],
                    vec![MenuAction {
                        id: "open".into(),
                        label: "Open".into(),
                        tone: ToneToken::Default,
                    }],
                ),
            ],
            SpaceToken::Sm,
            SpaceToken::Xs,
            AlignToken::Stretch,
        ),
        focus_node_id: Some("nav".into()),
        status_summary: Some("Demo ready".into()),
    };

    client.present_ui_tree(instance_id, 1, &tree).unwrap();
    let presented = loop {
        if let ExtensionHostEvent::PaneUiTreePresented {
            plugin_id,
            instance_id: got_id,
            revision,
            tree: got_tree,
            status_summary,
        } = events_rx.recv_blocking().unwrap()
        {
            break (plugin_id, got_id, revision, got_tree, status_summary);
        }
    };
    assert_eq!(presented.0, "corvid.demo");
    assert_eq!(presented.1, instance_id);
    assert_eq!(presented.2, 1);
    assert_eq!(presented.3, tree);
    assert_eq!(presented.4.as_deref(), Some("Demo ready"));

    // Stale / non-increasing revision is rejected.
    assert!(matches!(
        client.present_ui_tree(instance_id, 1, &tree),
        Err(SdkError::Protocol { code, .. }) if code == "StaleRoute"
    ));

    // Invalid tree (empty action_id) is rejected before sending.
    let invalid_tree = UiTree::new(UiNode::button("", "Bad", ButtonVariant::Ghost));
    assert!(matches!(
        client.present_ui_tree(instance_id, 2, &invalid_tree),
        Err(SdkError::InvalidArgument(_))
    ));

    // Host delivers semantic UI action back to the plugin.
    let action = UiAction::Click {
        action_id: "refresh".into(),
    };
    handle
        .send_ui_action("corvid.demo", instance_id, &action)
        .unwrap();
    match client_events.next() {
        Some(HostEvent::Pane(PaneHostEvent::UiAction {
            instance_id: got_id,
            action: got_action,
        })) => {
            assert_eq!(got_id, instance_id);
            assert_eq!(got_action, action);
        }
        other => panic!("expected UiAction event, got {other:?}"),
    }

    // Plugin without ui.pane permission cannot present UI trees (even with valid instance id).
    let (no_pane_client, _no_pane_events) =
        HostClient::connect(&runtime_dir, "corvid.no-pane", "0.1.0", &[]).unwrap();
    assert!(matches!(
        no_pane_client.present_ui_tree(instance_id, 2, &tree),
        Err(SdkError::PermissionDenied(_))
    ));

    drop(no_pane_client);
    drop(client);
    let _ = stop_tx.send_blocking(());
    let _ = server_thread.join().unwrap();
}
