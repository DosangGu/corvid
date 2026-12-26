pub mod canvas;
pub mod markdown;
pub mod prompts;
pub mod reader;
pub mod syntax;
pub mod ui;
pub mod viewer;

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use corvid_code_guide::protocol::{
    CODE_GUIDE_SERVICE_ID, CodeSpotlight, ReadingSession, TOPIC_QUESTIONS_UPDATED,
    TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED, UserQuestionPin,
};
use corvid_plugin_sdk::{
    FILE_VIEWER_VIEW_KIND, FileViewerState, HostClient, HostEvent, HostEventReceiver,
    OpenPluginPaneRequest, PaneAttachInfo, PaneHostEvent, PaneOpenTarget, PaneSurface,
    PaneTabArrangeAction, PluginPermission,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::canvas::TextRenderer;
use crate::prompts::build_guided_reading_prompt;
use crate::reader::{CODE_READER_VIEW_KIND, CodeReaderModel, CodeReaderPaneState, ReaderAction};
use crate::syntax::GrammarPackRegistry;
use crate::viewer::{FileViewerModel, ViewerAction};

pub const CODE_READER_PLUGIN_ID: &str = "corvid.code-reader";
pub const CODE_READER_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::UiPane,
    PluginPermission::UiCommands,
    PluginPermission::ReadWorkspaceFiles,
    PluginPermission::ReadWorkspaceGit,
    PluginPermission::ReadHosts,
    PluginPermission::ReadTerminals,
    PluginPermission::ServiceConsume,
    PluginPermission::ActionLaunchPane,
    PluginPermission::ActionFocus,
];

enum MountedKind {
    FileViewer(Box<FileViewerModel>),
    CodeReader(Box<CodeReaderModel>),
}

struct MountedPane {
    host_id: Option<Uuid>,
    surface: PaneSurface,
    kind: MountedKind,
    dirty: bool,
}

pub struct CodeReaderApp {
    client: HostClient,
    events: HostEventReceiver,
    text: TextRenderer,
    grammars: GrammarPackRegistry,
    mounted: HashMap<Uuid, MountedPane>,
    subscribed_guide_hosts: BTreeSet<Option<Uuid>>,
    subscribed_agents_local: bool,
}

impl CodeReaderApp {
    pub fn new(
        client: HostClient,
        events: HostEventReceiver,
        grammars: GrammarPackRegistry,
    ) -> Self {
        Self {
            client,
            events,
            text: TextRenderer::new(),
            grammars,
            mounted: HashMap::new(),
            subscribed_guide_hosts: BTreeSet::new(),
            subscribed_agents_local: false,
        }
    }

    pub fn run(&mut self) -> Result<()> {
        while let Some(event) = self.events.next() {
            if !self.handle_event(event)? {
                break;
            }
        }
        Ok(())
    }

    pub fn handle_event(&mut self, event: HostEvent) -> Result<bool> {
        match event {
            HostEvent::Retire => return Ok(false),
            HostEvent::ActionInvoked { action_id } if action_id == "open_file_viewer" => {
                let _ = self.client.open_plugin_pane(OpenPluginPaneRequest {
                    view_kind: FILE_VIEWER_VIEW_KIND.to_owned(),
                    title: Some("File Viewer".to_owned()),
                    state_json: None,
                    target: PaneOpenTarget::ReuseOrSplit,
                    host_id: None,
                    workspace_id: None,
                    focus: true,
                });
            }
            HostEvent::ActionInvoked { action_id } if action_id == "open_code_reader" => {
                let _ = self.client.open_plugin_pane(OpenPluginPaneRequest {
                    view_kind: CODE_READER_VIEW_KIND.to_owned(),
                    title: Some("Code Reader".to_owned()),
                    state_json: None,
                    target: PaneOpenTarget::NewTab,
                    host_id: None,
                    workspace_id: None,
                    focus: true,
                });
            }
            HostEvent::ServiceEvent(ev) if ev.service_id == CODE_GUIDE_SERVICE_ID => {
                self.handle_guide_event(ev.host_id, &ev.topic, &ev.payload_json);
            }
            HostEvent::ServiceEvent(ev)
                if ev.service_id == "ai.agents.v1" && ev.topic == "agents.updated" =>
            {
                self.handle_agents_updated(&ev.payload_json);
            }
            HostEvent::ServiceProviderChanged {
                service_id,
                available,
                host_id,
                ..
            } if service_id == CODE_GUIDE_SERVICE_ID => {
                let mut to_present = Vec::new();
                for (&id, entry) in &mut self.mounted {
                    if let MountedKind::CodeReader(model) = &mut entry.kind
                        && entry.host_id == host_id
                    {
                        model.guide_available = available;
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
                for id in to_present {
                    self.try_present(id);
                }
            }
            HostEvent::Pane(pane_event) => self.handle_pane_event(pane_event),
            _ => {}
        }
        Ok(true)
    }

    fn ensure_guide_subscription(&mut self, host_id: Option<Uuid>) {
        if self.subscribed_guide_hosts.contains(&host_id) {
            return;
        }
        let topics = &[
            TOPIC_SESSION_UPDATED,
            TOPIC_SPOTLIGHT_CHANGED,
            TOPIC_QUESTIONS_UPDATED,
        ];
        let res = match host_id {
            Some(target) => {
                self.client
                    .subscribe_service_on_host(target, CODE_GUIDE_SERVICE_ID, topics)
            }
            None => self.client.subscribe_service(CODE_GUIDE_SERVICE_ID, topics),
        };
        if res.is_ok() {
            self.subscribed_guide_hosts.insert(host_id);
        }
        if !self.subscribed_agents_local
            && self
                .client
                .subscribe_service("ai.agents.v1", &["agents.updated"])
                .is_ok()
        {
            self.subscribed_agents_local = true;
        }
    }

    fn handle_agents_updated(&mut self, payload: &[u8]) {
        #[derive(Deserialize)]
        struct AgentsSnapshot {
            #[serde(default)]
            agents: Vec<AgentRow>,
        }
        #[derive(Deserialize)]
        struct AgentRow {
            tab_id: Uuid,
            provider_id: String,
            #[serde(default)]
            session_title: Option<String>,
        }
        let Ok(snapshot) = serde_json::from_slice::<AgentsSnapshot>(payload) else {
            return;
        };
        for (&id, entry) in &mut self.mounted {
            let MountedKind::CodeReader(model) = &mut entry.kind else {
                continue;
            };
            let matched = snapshot
                .agents
                .iter()
                .find(|a| {
                    a.tab_id == model.tab_id
                        && a.provider_id == model.starter_provider
                        && a.session_title.is_some()
                })
                .or_else(|| {
                    snapshot
                        .agents
                        .iter()
                        .find(|a| a.tab_id == model.tab_id && a.session_title.is_some())
                });
            if let Some(agent) = matched {
                model.paired_agent_title = agent.session_title.clone();
                model.sync_tab_auto_title(id, &self.client);
            }
        }
    }

    fn handle_guide_event(&mut self, host_id: Option<Uuid>, topic: &str, payload: &[u8]) {
        let mut to_present = Vec::new();
        for (&id, entry) in &mut self.mounted {
            let MountedKind::CodeReader(model) = &mut entry.kind else {
                continue;
            };
            if host_id.is_some() && entry.host_id != host_id {
                continue;
            }
            match topic {
                TOPIC_SESSION_UPDATED => {
                    if let Ok(session) = serde_json::from_slice::<ReadingSession>(payload)
                        && session.workspace_id == model.workspace_id
                    {
                        model.apply_session(session, Some(&self.client));
                        model.sync_tab_auto_title(id, &self.client);
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
                TOPIC_SPOTLIGHT_CHANGED => {
                    if let Ok(spot) = serde_json::from_slice::<CodeSpotlight>(payload) {
                        let session_matches = model
                            .session
                            .as_ref()
                            .is_some_and(|s| s.session_id == spot.session_id);
                        if !session_matches {
                            continue;
                        }
                        model.apply_spotlight(spot, Some(&self.client));
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
                TOPIC_QUESTIONS_UPDATED => {
                    #[derive(Deserialize)]
                    struct QuestionsEvent {
                        session_id: Uuid,
                        questions: Vec<UserQuestionPin>,
                    }
                    if let Ok(ev) = serde_json::from_slice::<QuestionsEvent>(payload) {
                        model.apply_questions(ev.session_id, ev.questions);
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
                _ => {}
            }
        }
        for id in to_present {
            self.try_present(id);
        }
    }

    fn handle_pane_event(&mut self, event: PaneHostEvent) {
        match event {
            PaneHostEvent::Attached(info) => self.on_attached(info),
            PaneHostEvent::ConfigureSurface(cfg) => {
                let id = cfg.instance_id;
                if let Some(entry) = self.mounted.get_mut(&id) {
                    match &mut entry.kind {
                        MountedKind::FileViewer(model) => {
                            model.width_px = cfg.width_px;
                            model.height_px = cfg.height_px;
                            model.scale_factor = cfg.scale_factor.max(1.0);
                        }
                        MountedKind::CodeReader(model) => {
                            model.width_px = cfg.width_px;
                            model.height_px = cfg.height_px;
                            model.scale_factor = cfg.scale_factor.max(1.0);
                        }
                    }
                    if entry.surface.on_configure(&self.client, cfg).is_ok() {
                        entry.dirty = true;
                        self.try_present(id);
                    }
                }
            }
            PaneHostEvent::FrameAck {
                instance_id,
                generation,
                frame_id,
                released_slot,
            } => {
                if let Some(entry) = self.mounted.get_mut(&instance_id) {
                    entry
                        .surface
                        .on_frame_ack(generation, frame_id, released_slot);
                    if entry.dirty {
                        self.try_present(instance_id);
                    }
                }
            }
            PaneHostEvent::Input { instance_id, event } => {
                let Some(entry) = self.mounted.get_mut(&instance_id) else {
                    return;
                };
                match &mut entry.kind {
                    MountedKind::FileViewer(model) => match model.handle_input(event) {
                        ViewerAction::None => {}
                        ViewerAction::Redraw => self.mark_dirty_and_present(instance_id),
                        ViewerAction::CopyText(text) => {
                            let _ = self.client.set_pane_clipboard(instance_id, text);
                            self.mark_dirty_and_present(instance_id);
                        }
                        ViewerAction::Reload => {
                            model.load_file(&self.client, false);
                            self.mark_dirty_and_present(instance_id);
                        }
                        ViewerAction::LoadMore => {
                            model.load_file(&self.client, true);
                            self.mark_dirty_and_present(instance_id);
                        }
                    },
                    MountedKind::CodeReader(model) => {
                        match model.handle_input(event, Some(&self.client)) {
                            ReaderAction::None => {}
                            ReaderAction::Redraw => self.mark_dirty_and_present(instance_id),
                            ReaderAction::CopyText(text) => {
                                let _ = self.client.set_pane_clipboard(instance_id, text);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::LaunchPairedAgent => {
                                match model.launch_paired_agent(&self.client) {
                                    Ok(Some(prompt)) => {
                                        let _ = self.client.set_pane_clipboard(instance_id, prompt);
                                        model.transition_after_launch(&self.client);
                                    }
                                    Ok(None) => {
                                        model.transition_after_launch(&self.client);
                                    }
                                    Err(err) => model.notice = Some(err),
                                }
                                model.sync_tab_auto_title(instance_id, &self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::CopyStarterPrompt => {
                                let payload = model.build_reading_request_payload();
                                let req = corvid_code_guide::ReadingRequest {
                                    workspace_id: payload.workspace_id,
                                    scope: payload.scope,
                                    instruction: payload.instruction,
                                    provider_id: payload.provider_id,
                                    agent_pane_id: payload.agent_pane_id,
                                    updated_unix_ms: 0,
                                };
                                let prompt = build_guided_reading_prompt(&req);
                                let _ = self.client.set_pane_clipboard(instance_id, prompt);
                                model.notice = Some("Copied prompt to clipboard".to_owned());
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::FocusAgent => {
                                model.notice = Some("Focus agent terminal".to_owned());
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::LoadDiff => {
                                model.load_git_diff(&self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::LoadPrList => {
                                model.load_pr_list(&self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::LoadPrChecks(num) => {
                                model.load_pr_checks(&self.client, num);
                                model.sync_tab_auto_title(instance_id, &self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::LoadPrDiff(num) => {
                                model.load_pr_diff(&self.client, num);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::SubmitQuestion => {
                                model.submit_question(&self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::SyncContext => {
                                model.sync_context(&self.client);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::FlipSplitAxis => {
                                let _ = self
                                    .client
                                    .arrange_pane_tab(instance_id, PaneTabArrangeAction::FlipAxis);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::SwapPanes => {
                                let _ = self
                                    .client
                                    .arrange_pane_tab(instance_id, PaneTabArrangeAction::SwapPanes);
                                self.mark_dirty_and_present(instance_id);
                            }
                            ReaderAction::ToggleStepCompleted { step_id, completed } => {
                                model.toggle_step_completed(&self.client, &step_id, completed);
                                self.mark_dirty_and_present(instance_id);
                            }
                        }
                    }
                }
            }
            PaneHostEvent::Detached { instance_id } => {
                self.mounted.remove(&instance_id);
            }
        }
    }

    fn on_attached(&mut self, info: PaneAttachInfo) {
        let id = info.instance_id;
        let host_opt = (info.host_id != Uuid::nil()).then_some(info.host_id);
        if info.view_kind == CODE_READER_VIEW_KIND {
            self.ensure_guide_subscription(host_opt);
            let parsed = info
                .state_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<CodeReaderPaneState>(json).ok());
            let ws_id = parsed
                .as_ref()
                .map(|s| s.workspace_id)
                .unwrap_or(info.workspace_id);
            let mode = parsed.as_ref().map(|s| s.mode);
            if let Some(entry) = self.mounted.get_mut(&id)
                && let MountedKind::CodeReader(model) = &mut entry.kind
            {
                model.theme = info.theme;
                if let Some(m) = mode {
                    model.mode = m;
                }
                entry.dirty = true;
                self.try_present(id);
                return;
            }
            let mut model = CodeReaderModel::new(
                host_opt,
                ws_id,
                info.theme,
                info.width_px,
                info.height_px,
                info.scale_factor,
            );
            model.tab_id = info.tab_id;
            model.pane_id = info.pane_id;
            if let Some(m) = mode {
                model.mode = m;
            }
            model.load_available_agents(&self.client);
            self.mounted.insert(
                id,
                MountedPane {
                    host_id: host_opt,
                    surface: PaneSurface::new(id),
                    kind: MountedKind::CodeReader(Box::new(model)),
                    dirty: true,
                },
            );
            return;
        }

        let parsed_state = info
            .state_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<FileViewerState>(json).ok());
        if let Some(entry) = self.mounted.get_mut(&id)
            && let MountedKind::FileViewer(model) = &mut entry.kind
        {
            model.theme = info.theme;
            if let Some(state) = parsed_state {
                model.apply_state(state);
                model.load_file(&self.client, false);
            }
            entry.dirty = true;
            self.try_present(id);
            return;
        }
        let mut model =
            FileViewerModel::new(info.theme, info.width_px, info.height_px, info.scale_factor);
        if let Some(state) = parsed_state {
            model.apply_state(state);
            model.load_file(&self.client, false);
        }
        self.mounted.insert(
            id,
            MountedPane {
                host_id: host_opt,
                surface: PaneSurface::new(id),
                kind: MountedKind::FileViewer(Box::new(model)),
                dirty: true,
            },
        );
    }

    fn mark_dirty_and_present(&mut self, id: Uuid) {
        if let Some(entry) = self.mounted.get_mut(&id) {
            entry.dirty = true;
        }
        self.try_present(id);
    }

    fn try_present(&mut self, id: Uuid) {
        let Some(entry) = self.mounted.get_mut(&id) else {
            return;
        };
        if !entry.surface.can_present() {
            return;
        }
        let stride = entry.surface.stride_bytes();
        let Ok(buf) = entry.surface.back_buffer_mut() else {
            return;
        };
        let opts = match &mut entry.kind {
            MountedKind::FileViewer(model) => {
                model.render(buf, stride, &mut self.text, &self.grammars)
            }
            MountedKind::CodeReader(model) => {
                model.render(buf, stride, &mut self.text, &self.grammars)
            }
        };
        if entry.surface.present(&self.client, opts).is_ok() {
            entry.dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use corvid_code_guide::protocol::{CodePointer, ReadingScope, WalkthroughStep};
    use corvid_extension_host::{
        ExtensionHostEvent, ExtensionHostMediator, ExtensionRegistry, ExtensionServer,
        HostSurfaceShm, PluginManifest, PluginTrust, discover_in_dirs,
    };
    use corvid_protocol::ProtocolFault;
    use corvid_protocol::wire::{
        AttachPluginPane, ConfigurePaneSurface, PaneFrameAck, PaneSurfaceTransport,
        PaneThemePalette, ServiceEventBatch, ServiceEventItem, WorkspaceGitQueryRequest,
        WorkspaceGitQueryResponse, WorkspaceListDirRequest, WorkspaceListDirResponse,
        WorkspaceReadFileRequest, WorkspaceReadFileResponse,
    };

    use super::*;

    struct MockMediator {
        files: Mutex<HashMap<String, WorkspaceReadFileResponse>>,
    }

    impl ExtensionHostMediator for MockMediator {
        fn workspace_read_file(
            &self,
            req: WorkspaceReadFileRequest,
        ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
            let guard = self.files.lock().unwrap();
            if let Some(resp) = guard.get(&req.relative_path) {
                Ok(resp.clone())
            } else {
                Err(ProtocolFault::new("PermissionDenied", "denied"))
            }
        }
        fn workspace_list_dir(
            &self,
            _req: WorkspaceListDirRequest,
        ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
            Err(ProtocolFault::new("UnsupportedCapability", "unused"))
        }
        fn workspace_git_query(
            &self,
            _req: WorkspaceGitQueryRequest,
        ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
            Err(ProtocolFault::new("UnsupportedCapability", "unused"))
        }
    }

    #[test]
    fn code_reader_e2e_attaches_fetches_renders_anchors_and_reattaches() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let p_dir = plugins_dir.join("code-reader");
        std::fs::create_dir_all(&p_dir).unwrap();
        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
        let manifest =
            PluginManifest::load_from_file(&manifest_path, PluginTrust::Bundled).unwrap();
        assert_eq!(manifest.id, CODE_READER_PLUGIN_ID);
        std::fs::write(
            p_dir.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let ext_dir = dir.path().join("ext");
        let host_id = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[plugins_dir], &[]));
        let (server, handle, server_events) =
            ExtensionServer::new(&ext_dir, registry, host_id, Uuid::new_v4()).unwrap();

        let mut files = HashMap::new();
        files.insert(
            "src/main.rs".to_owned(),
            WorkspaceReadFileResponse {
                content: b"fn alpha() {}\nfn beta() {}\nfn gamma() {}\n".to_vec(),
                truncated: true,
                total_bytes: 200,
                is_binary: false,
            },
        );
        files.insert(
            "bin.dat".to_owned(),
            WorkspaceReadFileResponse {
                content: Vec::new(),
                truncated: false,
                total_bytes: 64,
                is_binary: true,
            },
        );
        handle.set_mediator(Arc::new(MockMediator {
            files: Mutex::new(files),
        }));

        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let (ready_tx, ready_rx) = async_channel::bounded::<()>(1);
        let server_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(server.run(stop_rx, Some(ready_tx)))
        });
        ready_rx.recv_blocking().unwrap();

        let (client, events) = HostClient::connect(
            &ext_dir,
            CODE_READER_PLUGIN_ID,
            env!("CARGO_PKG_VERSION"),
            CODE_READER_PERMISSIONS,
        )
        .unwrap();
        let mut app = CodeReaderApp::new(client, events, GrammarPackRegistry::default());

        let instance_id = Uuid::new_v4();
        let state1 = FileViewerState {
            host_id: Some(host_id),
            workspace_id: ws_id,
            path: "src/main.rs".into(),
            start_line: Some(2),
            end_line: Some(3),
            source_uri: None,
        };
        let attach_req = AttachPluginPane {
            instance_id: instance_id.to_string(),
            host_id: host_id.to_string(),
            workspace_id: ws_id.to_string(),
            tab_id: Uuid::new_v4().to_string(),
            pane_id: Uuid::new_v4().to_string(),
            view_kind: FILE_VIEWER_VIEW_KIND.into(),
            title: Some("main.rs".into()),
            state_json: Some(serde_json::to_string(&state1).unwrap()),
            theme: Some(PaneThemePalette {
                background_rgb: 0x18181b,
                surface_rgb: 0x222228,
                foreground_rgb: 0xe4e4e7,
                muted_rgb: 0x9ca3af,
                accent_rgb: 0x60a5fa,
                border_rgb: 0x3f3f46,
                dark: true,
            }),
            width_px: 320,
            height_px: 180,
            scale_factor: 1.0,
        };
        handle
            .attach_plugin_pane(CODE_READER_PLUGIN_ID, attach_req.clone())
            .unwrap();
        let shm = HostSurfaceShm::create(320, 180).unwrap();
        let layout = shm.layout();
        handle
            .configure_pane_surface(
                CODE_READER_PLUGIN_ID,
                ConfigurePaneSurface {
                    instance_id: instance_id.to_string(),
                    generation: 1,
                    transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
                    width_px: 320,
                    height_px: 180,
                    scale_factor: 1.0,
                    shm_name: shm.shm_name().to_owned(),
                    stride_bytes: layout.stride_bytes,
                    slot0_offset: layout.slot0_offset,
                    slot1_offset: layout.slot1_offset,
                    total_bytes: layout.total_bytes as u64,
                },
            )
            .unwrap();

        let ev1 = app.events.next().unwrap();
        assert!(app.handle_event(ev1).unwrap());
        let ev2 = app.events.next().unwrap();
        assert!(app.handle_event(ev2).unwrap());

        let mut frame1 = None;
        for _ in 0..20 {
            if let Ok(ExtensionHostEvent::PaneFramePresented { frame, .. }) =
                server_events.try_recv()
            {
                frame1 = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let frame1 = frame1.expect("expected first presented frame");
        assert_eq!(
            frame1.status_summary.as_deref(),
            Some("src/main.rs:2-3 (3 lines+)")
        );

        handle.ack_pane_frame(
            CODE_READER_PLUGIN_ID,
            PaneFrameAck {
                instance_id: instance_id.to_string(),
                generation: 1,
                frame_id: frame1.frame_id,
                released_slot: frame1.slot,
            },
        );
        let ack_ev = app.events.next().unwrap();
        assert!(app.handle_event(ack_ev).unwrap());

        let mut attach2 = attach_req;
        attach2.state_json = Some(
            serde_json::to_string(&FileViewerState {
                host_id: Some(host_id),
                workspace_id: ws_id,
                path: "bin.dat".into(),
                start_line: None,
                end_line: None,
                source_uri: None,
            })
            .unwrap(),
        );
        handle
            .reattach_plugin_pane_state(CODE_READER_PLUGIN_ID, attach2)
            .unwrap();
        let ev3 = app.events.next().unwrap();
        assert!(app.handle_event(ev3).unwrap());

        let mut frame2 = None;
        for _ in 0..20 {
            if let Ok(ExtensionHostEvent::PaneFramePresented { frame, .. }) =
                server_events.try_recv()
            {
                frame2 = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let frame2 = frame2.expect("expected second presented frame after re-attach");
        assert_eq!(
            frame2.status_summary.as_deref(),
            Some("bin.dat (binary 64B)")
        );

        // Mount a code_reader pane alongside file_viewer and verify live spotlight event delivery.
        let reader_id = Uuid::new_v4();
        let reader_attach = AttachPluginPane {
            instance_id: reader_id.to_string(),
            host_id: host_id.to_string(),
            workspace_id: ws_id.to_string(),
            tab_id: Uuid::new_v4().to_string(),
            pane_id: Uuid::new_v4().to_string(),
            view_kind: CODE_READER_VIEW_KIND.into(),
            title: Some("Code Reader".into()),
            state_json: Some(
                serde_json::to_string(&CodeReaderPaneState {
                    host_id: Some(host_id),
                    workspace_id: ws_id,
                    session_id: None,
                    mode: crate::reader::ReaderMode::Starter,
                })
                .unwrap(),
            ),
            theme: Some(PaneThemePalette {
                background_rgb: 0x18181b,
                surface_rgb: 0x222228,
                foreground_rgb: 0xe4e4e7,
                muted_rgb: 0x9ca3af,
                accent_rgb: 0x60a5fa,
                border_rgb: 0x3f3f46,
                dark: true,
            }),
            width_px: 640,
            height_px: 360,
            scale_factor: 1.0,
        };
        handle
            .attach_plugin_pane(CODE_READER_PLUGIN_ID, reader_attach)
            .unwrap();
        let r_shm = HostSurfaceShm::create(640, 360).unwrap();
        let r_layout = r_shm.layout();
        handle
            .configure_pane_surface(
                CODE_READER_PLUGIN_ID,
                ConfigurePaneSurface {
                    instance_id: reader_id.to_string(),
                    generation: 1,
                    transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
                    width_px: 640,
                    height_px: 360,
                    scale_factor: 1.0,
                    shm_name: r_shm.shm_name().to_owned(),
                    stride_bytes: r_layout.stride_bytes,
                    slot0_offset: r_layout.slot0_offset,
                    slot1_offset: r_layout.slot1_offset,
                    total_bytes: r_layout.total_bytes as u64,
                },
            )
            .unwrap();

        let r_ev1 = app.events.next().unwrap();
        assert!(app.handle_event(r_ev1).unwrap());
        let r_ev2 = app.events.next().unwrap();
        assert!(app.handle_event(r_ev2).unwrap());

        let mut r_frame1 = None;
        for _ in 0..20 {
            if let Ok(ExtensionHostEvent::PaneFramePresented { frame, .. }) =
                server_events.try_recv()
                && frame.instance_id == reader_id.to_string()
            {
                r_frame1 = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let r_frame1 = r_frame1.expect("expected starter frame");
        assert_eq!(
            r_frame1.status_summary.as_deref(),
            Some("Code Reader · Starter")
        );

        handle.ack_pane_frame(
            CODE_READER_PLUGIN_ID,
            PaneFrameAck {
                instance_id: reader_id.to_string(),
                generation: 1,
                frame_id: r_frame1.frame_id,
                released_slot: r_frame1.slot,
            },
        );
        let r_ack = app.events.next().unwrap();
        assert!(app.handle_event(r_ack).unwrap());

        // Deliver a walkthrough session event and verify switch to Walkthrough view.
        let session = ReadingSession {
            session_id: Uuid::new_v4(),
            workspace_id: ws_id,
            title: "Alpha Tour".into(),
            scope: ReadingScope::Topic {
                query: "alpha".into(),
            },
            summary: None,
            steps: vec![WalkthroughStep {
                id: "s1".into(),
                order: 1,
                chapter: None,
                title: "Alpha".into(),
                markdown: "Look at [src/main.rs:1]".into(),
                primary_target: CodePointer {
                    relative_path: "src/main.rs".into(),
                    start_line: 1,
                    end_line: 2,
                    anchor_text: None,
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
            spotlight: None,
            questions: Vec::new(),
            updated_unix_ms: 1,
        };
        handle.deliver_remote_service_events(
            host_id,
            ServiceEventBatch {
                events: vec![ServiceEventItem {
                    service_id: CODE_GUIDE_SERVICE_ID.into(),
                    topic: TOPIC_SESSION_UPDATED.into(),
                    payload_json: serde_json::to_vec(&session).unwrap(),
                    sequence: 1,
                    host_id: Some(host_id.to_string()),
                }],
            },
        );
        app.handle_guide_event(
            Some(host_id),
            TOPIC_SESSION_UPDATED,
            &serde_json::to_vec(&session).unwrap(),
        );
        let mut r_frame2 = None;
        for _ in 0..20 {
            if let Ok(ExtensionHostEvent::PaneFramePresented { frame, .. }) =
                server_events.try_recv()
                && frame.instance_id == reader_id.to_string()
            {
                r_frame2 = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let r_frame2 = r_frame2.expect("expected walkthrough frame");
        assert_eq!(
            r_frame2.status_summary.as_deref(),
            Some("Alpha Tour (0/1, follow)")
        );

        drop(app);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
