pub mod engine;
pub mod mcp;
pub mod protocol;
pub mod scm;
pub mod service;

pub use engine::{CodeGuideEngine, EngineError, WorkspaceFileReader, snap_line_anchor};
pub use protocol::{
    CODE_GUIDE_PLUGIN_ID, CODE_GUIDE_SERVICE_ID, ReadingRequest, ReadingScope, ReadingSession,
    TOPIC_QUESTIONS_UPDATED, TOPIC_REQUEST_UPDATED, TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED,
};
pub use scm::{
    CiRollupStatus, PrCheckItem, PrChecksResponse, PrDiffResponse, PrListQuery, PrListResponse,
    PrNumberQuery, PullRequestDetail, PullRequestSummary, SCM_PR_SERVICE_ID,
    ScmCapabilitiesResponse, ScmPrService,
};
pub use service::{CODE_GUIDE_PERMISSIONS, handle_service_call, run_service};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use corvid_extension_host::{
        ExtensionRegistry, ExtensionServer, PluginManifest, PluginPermission, PluginTrust,
        discover_in_dirs,
    };
    use corvid_plugin_sdk::{HostClient, HostEvent};
    use uuid::Uuid;

    use crate::protocol::{
        CODE_GUIDE_PLUGIN_ID, CODE_GUIDE_SERVICE_ID, CodePointer, CreateWalkthroughPayload,
        ReadingScope, ReadingSession, TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED,
        WalkthroughStep,
    };
    use crate::service::{CODE_GUIDE_PERMISSIONS, run_service};

    #[test]
    fn code_guide_service_e2e_creates_walkthrough_and_publishes_events() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let g_dir = plugins_dir.join("code-guide");
        let c_dir = plugins_dir.join("consumer");
        std::fs::create_dir_all(&g_dir).unwrap();
        std::fs::create_dir_all(&c_dir).unwrap();

        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
        let guide_manifest =
            PluginManifest::load_from_file(&manifest_path, PluginTrust::Bundled).unwrap();
        std::fs::write(
            g_dir.join("plugin.json"),
            serde_json::to_vec(&guide_manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(
            c_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.consumer",
                "name": "Consumer",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["local"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["service.consume"],
                "requires": ["code.guide.v1", "scm.pr.v1"]
            }"#,
        )
        .unwrap();

        let host_id = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let ext_dir = dir.path().join("ext");
        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(
            std::slice::from_ref(&plugins_dir),
            std::slice::from_ref(&plugins_dir),
        ));
        let (server, handle, _events) =
            ExtensionServer::new(&ext_dir, registry, host_id, Uuid::new_v4()).unwrap();

        struct MockFiles;
        impl corvid_extension_host::ExtensionHostMediator for MockFiles {
            fn workspace_read_file(
                &self,
                _req: corvid_protocol::wire::WorkspaceReadFileRequest,
            ) -> Result<
                corvid_protocol::wire::WorkspaceReadFileResponse,
                corvid_protocol::ProtocolFault,
            > {
                Ok(corvid_protocol::wire::WorkspaceReadFileResponse {
                    content: b"line1\nfn target() {}\nline3\n".to_vec(),
                    truncated: false,
                    total_bytes: 27,
                    is_binary: false,
                })
            }
            fn workspace_list_dir(
                &self,
                _req: corvid_protocol::wire::WorkspaceListDirRequest,
            ) -> Result<
                corvid_protocol::wire::WorkspaceListDirResponse,
                corvid_protocol::ProtocolFault,
            > {
                Err(corvid_protocol::ProtocolFault::new(
                    "UnsupportedCapability",
                    "unused",
                ))
            }
            fn workspace_git_query(
                &self,
                _req: corvid_protocol::wire::WorkspaceGitQueryRequest,
            ) -> Result<
                corvid_protocol::wire::WorkspaceGitQueryResponse,
                corvid_protocol::ProtocolFault,
            > {
                Err(corvid_protocol::ProtocolFault::new(
                    "UnsupportedCapability",
                    "unused",
                ))
            }
        }
        handle.set_mediator(Arc::new(MockFiles));

        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let (ready_tx, ready_rx) = async_channel::bounded::<()>(1);
        let server_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(server.run(stop_rx, Some(ready_tx)))
        });
        ready_rx.recv_blocking().unwrap();

        let (guide_client, guide_events) = HostClient::connect(
            &ext_dir,
            CODE_GUIDE_PLUGIN_ID,
            env!("CARGO_PKG_VERSION"),
            CODE_GUIDE_PERMISSIONS,
        )
        .unwrap();
        let service_thread = std::thread::spawn(move || run_service(guide_client, guide_events));

        let (consumer, cons_events) = HostClient::connect(
            &ext_dir,
            "community.consumer",
            "0.1.0",
            &[PluginPermission::ServiceConsume],
        )
        .unwrap();
        consumer
            .subscribe_service(
                CODE_GUIDE_SERVICE_ID,
                &[TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED],
            )
            .unwrap();
        // Wait for provider availability event.
        assert!(matches!(
            cons_events.next(),
            Some(HostEvent::ServiceProviderChanged {
                available: true,
                ..
            })
        ));

        let created: ReadingSession = consumer
            .call_service_json(
                CODE_GUIDE_SERVICE_ID,
                "create_walkthrough",
                &CreateWalkthroughPayload {
                    workspace_id: ws_id,
                    source_pane_id: None,
                    title: "Target Tour".into(),
                    scope: ReadingScope::Topic {
                        query: "target".into(),
                    },
                    summary: Some("short".into()),
                    steps: vec![WalkthroughStep {
                        id: "s1".into(),
                        order: 1,
                        chapter: None,
                        title: "Target".into(),
                        markdown: "See line 2".into(),
                        primary_target: CodePointer {
                            relative_path: "src/lib.rs".into(),
                            start_line: 1,
                            end_line: 1,
                            anchor_text: Some("fn target".into()),
                            label: None,
                            git_ref: None,
                            drifted: false,
                            snap_delta: 0,
                            file_modified: false,
                        },
                        secondary_targets: Vec::new(),
                        callouts: Vec::new(),
                        completed: false,
                    }],
                },
            )
            .unwrap();
        assert_eq!(created.steps[0].primary_target.start_line, 2);

        let mut saw_session = false;
        let mut saw_spotlight = false;
        for _ in 0..4 {
            match cons_events.next() {
                Some(HostEvent::ServiceEvent(ev)) if ev.topic == TOPIC_SESSION_UPDATED => {
                    saw_session = true;
                }
                Some(HostEvent::ServiceEvent(ev)) if ev.topic == TOPIC_SPOTLIGHT_CHANGED => {
                    saw_spotlight = true;
                }
                _ => {}
            }
            if saw_session && saw_spotlight {
                break;
            }
        }
        assert!(saw_session && saw_spotlight);

        let caps: crate::scm::ScmCapabilitiesResponse = consumer
            .call_service_json(
                crate::scm::SCM_PR_SERVICE_ID,
                "get_capabilities",
                &serde_json::json!({}),
            )
            .unwrap();
        assert!(caps.read_only);
        assert!(!caps.can_post_pr_comment);

        let mcp_tools: serde_json::Value = consumer
            .call_service_json(
                CODE_GUIDE_SERVICE_ID,
                "mcp.list_tools",
                &serde_json::json!({}),
            )
            .unwrap();
        assert!(
            mcp_tools["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|item| item["name"] == "focus_code"))
        );
        let pane_id = Uuid::new_v4();
        let mcp_spot: crate::protocol::CodeSpotlight = consumer
            .call_service_json(
                CODE_GUIDE_SERVICE_ID,
                "mcp.call_tool",
                &serde_json::json!({
                    "name": "focus_code",
                    "arguments": {
                        "target": {
                            "relative_path": "src/lib.rs",
                            "start_line": 2,
                            "end_line": 2,
                        },
                        "explanation": "Via MCP provider"
                    },
                    "context": {
                        "workspace_id": ws_id,
                        "pane_id": pane_id,
                    }
                }),
            )
            .unwrap();
        assert_eq!(mcp_spot.workspace_id, Some(ws_id));
        assert_eq!(mcp_spot.source_pane_id, Some(pane_id));
        assert_eq!(mcp_spot.explanation.as_deref(), Some("Via MCP provider"));

        drop(consumer);
        drop(cons_events);
        handle.retire_all();
        service_thread.join().unwrap().unwrap();
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
