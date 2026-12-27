pub mod canvas;
pub mod markdown;
pub mod reader;
pub mod syntax;
pub mod ui;
pub mod viewer;

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use corvid_code_guide::protocol::{
    CODE_GUIDE_SERVICE_ID, CodeSpotlight, ReadingSession, SessionListResponse,
    TOPIC_QUESTIONS_UPDATED, TOPIC_SESSION_UPDATED, TOPIC_SPOTLIGHT_CHANGED, UserQuestionPin,
    WorkspaceQuery,
};
use corvid_plugin_sdk::{
    FILE_VIEWER_VIEW_KIND, FileViewerState, HostClient, HostConnection, HostEvent,
    HostEventReceiver, HubEvent, HubTopic, OpenPluginPaneRequest, PaneAttachInfo, PaneHostEvent,
    PaneOpenTarget, PaneSurface, PaneTabArrangeAction, PluginPermission,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::canvas::TextRenderer;
use crate::reader::{
    CODE_READER_VIEW_KIND, CodeReaderModel, CodeReaderPaneState, ReaderAction, ReaderMode,
    call_guide_json,
};
use crate::syntax::GrammarPackRegistry;

pub const CODE_READER_PLUGIN_ID: &str = "corvid.code-reader";
pub const CODE_READER_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::UiPane,
    PluginPermission::UiCommands,
    PluginPermission::ReadWorkspaceFiles,
    PluginPermission::ReadWorkspaceGit,
    PluginPermission::ReadHosts,
    PluginPermission::ServiceConsume,
];

#[derive(Clone, Default)]
struct CachedGuideState {
    session: Option<ReadingSession>,
    spotlight: Option<CodeSpotlight>,
}

struct MountedPane {
    host_id: Option<Uuid>,
    workspace_id: Uuid,
    surface: PaneSurface,
    model: Box<CodeReaderModel>,
    dirty: bool,
}

fn host_matches(event_host: Option<Uuid>, pane_host: Option<Uuid>) -> bool {
    event_host.is_none() || pane_host == event_host
}

fn file_pane_title(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    if file.is_empty() {
        "Code Reader".to_owned()
    } else {
        format!("Code Reader · {file}")
    }
}

pub struct CodeReaderApp {
    client: HostClient,
    events: HostEventReceiver,
    text: TextRenderer,
    grammars: GrammarPackRegistry,
    mounted: HashMap<Uuid, MountedPane>,
    subscribed_guide_hosts: BTreeSet<Option<Uuid>>,
    cached_guides: HashMap<(Option<Uuid>, Uuid), CachedGuideState>,
    auto_open_in_flight: BTreeSet<(Option<Uuid>, Uuid)>,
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
            cached_guides: HashMap::new(),
            auto_open_in_flight: BTreeSet::new(),
        }
    }

    pub fn init_background_subscriptions(&mut self) {
        self.ensure_guide_subscription(None);
        if let Ok(events) = self.client.subscribe_hub_events(&[HubTopic::Hosts], true) {
            self.handle_hub_events(events);
        } else if let Ok(hosts) = self.client.list_hosts() {
            for host in hosts {
                if host.connection == HostConnection::Ready {
                    self.ensure_guide_subscription(Some(host.host_id));
                }
            }
        }
    }

    pub fn run(&mut self) -> Result<()> {
        self.init_background_subscriptions();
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
            HostEvent::ActionInvoked { action_id }
                if action_id == "open_code_reader" || action_id == "open_file_viewer" =>
            {
                let _ = self.client.open_plugin_pane(OpenPluginPaneRequest {
                    view_kind: CODE_READER_VIEW_KIND.to_owned(),
                    title: Some("Code Reader".to_owned()),
                    state_json: None,
                    target: PaneOpenTarget::ReuseOrSplit,
                    host_id: None,
                    workspace_id: None,
                    focus: true,
                    source_pane_id: None,
                });
            }
            HostEvent::HubEvents(events) => {
                self.handle_hub_events(events);
            }
            HostEvent::ServiceEvent(ev) if ev.service_id == CODE_GUIDE_SERVICE_ID => {
                self.handle_guide_event(ev.host_id, &ev.topic, &ev.payload_json);
            }
            HostEvent::ServiceProviderChanged {
                service_id,
                available,
                host_id,
                ..
            } if service_id == CODE_GUIDE_SERVICE_ID => {
                if available {
                    self.ensure_guide_subscription(host_id);
                }
                let mut to_present = Vec::new();
                for (&id, entry) in &mut self.mounted {
                    if host_matches(host_id, entry.host_id) {
                        entry.model.guide_available = available;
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

    fn handle_hub_events(&mut self, events: Vec<HubEvent>) {
        for event in events {
            if let HubEvent::HostStateChanged(host) = event {
                match host.connection {
                    HostConnection::Ready => self.ensure_guide_subscription(Some(host.host_id)),
                    HostConnection::Offline | HostConnection::Incompatible => {
                        self.subscribed_guide_hosts.remove(&Some(host.host_id));
                    }
                    HostConnection::Connecting => {}
                }
            }
        }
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
    }

    fn resolve_workspace_for_session(
        &self,
        host_id: Option<Uuid>,
        session_id: Uuid,
    ) -> Option<Uuid> {
        if let Some(((_, ws_id), _)) = self.cached_guides.iter().find(|((h, _), cache)| {
            host_matches(host_id, *h)
                && cache
                    .session
                    .as_ref()
                    .is_some_and(|s| s.session_id == session_id)
        }) {
            return Some(*ws_id);
        }
        self.mounted
            .values()
            .find(|entry| {
                host_matches(host_id, entry.host_id)
                    && entry
                        .model
                        .session
                        .as_ref()
                        .is_some_and(|s| s.session_id == session_id)
            })
            .map(|entry| entry.workspace_id)
    }

    fn maybe_auto_open(
        &mut self,
        host_id: Option<Uuid>,
        workspace_id: Uuid,
        source_pane_id: Option<Uuid>,
        title: Option<String>,
    ) {
        if self.auto_open_in_flight.contains(&(host_id, workspace_id)) {
            return;
        }
        let Ok(state_json) = serde_json::to_string(&CodeReaderPaneState {
            host_id,
            workspace_id,
            session_id: None,
            mode: ReaderMode::Walkthrough,
        }) else {
            return;
        };
        if self
            .client
            .open_plugin_pane(OpenPluginPaneRequest {
                view_kind: CODE_READER_VIEW_KIND.to_owned(),
                title,
                state_json: Some(state_json),
                target: PaneOpenTarget::ReuseOrSplit,
                host_id,
                workspace_id: Some(workspace_id),
                focus: false,
                source_pane_id,
            })
            .is_ok()
        {
            self.auto_open_in_flight.insert((host_id, workspace_id));
        }
    }

    fn handle_guide_event(&mut self, host_id: Option<Uuid>, topic: &str, payload: &[u8]) {
        let mut to_present = Vec::new();
        match topic {
            TOPIC_SESSION_UPDATED => {
                let Ok(session) = serde_json::from_slice::<ReadingSession>(payload) else {
                    return;
                };
                {
                    let cache = self
                        .cached_guides
                        .entry((host_id, session.workspace_id))
                        .or_default();
                    cache.spotlight = session.spotlight.clone();
                    cache.session = Some(session.clone());
                }
                for (&id, entry) in &mut self.mounted {
                    if entry.workspace_id == session.workspace_id
                        && host_matches(host_id, entry.host_id)
                    {
                        entry
                            .model
                            .apply_session(session.clone(), Some(&self.client));
                        entry.model.sync_pane_title(id, &self.client);
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
                if to_present.is_empty() {
                    let title = session
                        .spotlight
                        .as_ref()
                        .map(|s| file_pane_title(&s.target.relative_path))
                        .or_else(|| {
                            (!session.title.trim().is_empty())
                                .then(|| format!("Code Reader · {}", session.title.trim()))
                        });
                    self.maybe_auto_open(
                        host_id,
                        session.workspace_id,
                        session.source_pane_id,
                        title,
                    );
                }
            }
            TOPIC_SPOTLIGHT_CHANGED => {
                let Ok(spot) = serde_json::from_slice::<CodeSpotlight>(payload) else {
                    return;
                };
                let ws_id = spot
                    .workspace_id
                    .or_else(|| self.resolve_workspace_for_session(host_id, spot.session_id));
                if let Some(ws) = ws_id {
                    let cache = self.cached_guides.entry((host_id, ws)).or_default();
                    cache.spotlight = Some(spot.clone());
                }
                for (&id, entry) in &mut self.mounted {
                    let session_matches = entry
                        .model
                        .session
                        .as_ref()
                        .is_some_and(|s| s.session_id == spot.session_id);
                    let workspace_matches = ws_id.is_some_and(|ws| {
                        entry.workspace_id == ws && host_matches(host_id, entry.host_id)
                    });
                    if !session_matches && !workspace_matches {
                        continue;
                    }
                    entry
                        .model
                        .apply_spotlight(spot.clone(), Some(&self.client));
                    entry.model.sync_pane_title(id, &self.client);
                    entry.dirty = true;
                    to_present.push(id);
                }
                if to_present.is_empty()
                    && let Some(ws) = ws_id
                {
                    self.maybe_auto_open(
                        host_id,
                        ws,
                        spot.source_pane_id,
                        Some(file_pane_title(&spot.target.relative_path)),
                    );
                }
            }
            TOPIC_QUESTIONS_UPDATED => {
                #[derive(Deserialize)]
                struct QuestionsEvent {
                    session_id: Uuid,
                    questions: Vec<UserQuestionPin>,
                }
                let Ok(ev) = serde_json::from_slice::<QuestionsEvent>(payload) else {
                    return;
                };
                for cache in self.cached_guides.values_mut() {
                    if let Some(session) = &mut cache.session
                        && session.session_id == ev.session_id
                    {
                        session.questions = ev.questions.clone();
                    }
                }
                for (&id, entry) in &mut self.mounted {
                    if !host_matches(host_id, entry.host_id) {
                        continue;
                    }
                    if entry
                        .model
                        .session
                        .as_ref()
                        .is_some_and(|s| s.session_id == ev.session_id)
                    {
                        entry
                            .model
                            .apply_questions(ev.session_id, ev.questions.clone());
                        entry.dirty = true;
                        to_present.push(id);
                    }
                }
            }
            _ => {}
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
                    let scale = cfg.scale_factor.max(1.0);
                    entry.model.width_px = cfg.width_px;
                    entry.model.height_px = cfg.height_px;
                    entry.model.scale_factor = scale;
                    entry.model.viewer.width_px = cfg.width_px;
                    entry.model.viewer.height_px = cfg.height_px;
                    entry.model.viewer.scale_factor = scale;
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
                match entry.model.handle_input(event, Some(&self.client)) {
                    ReaderAction::None => {}
                    ReaderAction::Redraw => self.mark_dirty_and_present(instance_id),
                    ReaderAction::CopyText(text) => {
                        let _ = self.client.set_pane_clipboard(instance_id, text);
                        self.mark_dirty_and_present(instance_id);
                    }
                    ReaderAction::LoadDiff => {
                        entry.model.load_git_diff(&self.client);
                        self.mark_dirty_and_present(instance_id);
                    }
                    ReaderAction::SubmitQuestion => {
                        entry.model.submit_question(&self.client);
                        self.mark_dirty_and_present(instance_id);
                    }
                    ReaderAction::SyncContext => {
                        entry.model.sync_context(&self.client);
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
                        entry
                            .model
                            .toggle_step_completed(&self.client, &step_id, completed);
                        self.mark_dirty_and_present(instance_id);
                    }
                }
            }
            PaneHostEvent::Detached { instance_id } => {
                self.mounted.remove(&instance_id);
            }
        }
    }

    fn apply_initial_guide_state(
        &self,
        model: &mut CodeReaderModel,
        host_opt: Option<Uuid>,
        ws_id: Uuid,
    ) {
        if let Some(cache) = self
            .cached_guides
            .get(&(host_opt, ws_id))
            .or_else(|| self.cached_guides.get(&(None, ws_id)))
            .cloned()
        {
            if let Some(session) = cache.session {
                model.apply_session(session, Some(&self.client));
            }
            if let Some(spot) = cache.spotlight {
                model.apply_spotlight(spot, Some(&self.client));
            }
            return;
        }
        let query = WorkspaceQuery {
            workspace_id: ws_id,
        };
        let resp = call_guide_json::<_, SessionListResponse>(
            &self.client,
            host_opt,
            "list_sessions",
            &query,
        )
        .or_else(|_| {
            if host_opt.is_some() {
                call_guide_json::<_, SessionListResponse>(
                    &self.client,
                    None,
                    "list_sessions",
                    &query,
                )
            } else {
                Err("list_sessions unavailable".to_owned())
            }
        });
        if let Ok(list) = resp
            && let Some(latest) = list
                .sessions
                .into_iter()
                .max_by_key(|session| session.updated_unix_ms)
        {
            model.apply_session(latest, Some(&self.client));
        }
    }

    fn on_attached(&mut self, info: PaneAttachInfo) {
        let id = info.instance_id;
        let host_opt = (info.host_id != Uuid::nil()).then_some(info.host_id);
        let file_state = info
            .state_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<FileViewerState>(json).ok());
        let reader_state = if file_state.is_none() {
            info.state_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<CodeReaderPaneState>(json).ok())
        } else {
            None
        };
        let ws_id = file_state
            .as_ref()
            .map(|s| s.workspace_id)
            .or_else(|| reader_state.as_ref().map(|s| s.workspace_id))
            .unwrap_or(info.workspace_id);

        self.auto_open_in_flight.remove(&(host_opt, ws_id));
        self.auto_open_in_flight.remove(&(None, ws_id));
        self.ensure_guide_subscription(None);
        if host_opt.is_some() {
            self.ensure_guide_subscription(host_opt);
        }

        if let Some(entry) = self.mounted.get_mut(&id) {
            entry.host_id = host_opt;
            entry.workspace_id = ws_id;
            entry.model.host_id = host_opt;
            entry.model.workspace_id = ws_id;
            entry.model.tab_id = info.tab_id;
            entry.model.pane_id = info.pane_id;
            entry.model.theme = info.theme;
            entry.model.viewer.theme = info.theme;
            if let Some(state) = file_state {
                entry.model.apply_file_state(state, Some(&self.client));
                entry.model.sync_pane_title(id, &self.client);
            } else if let Some(rs) = reader_state {
                entry.model.mode = rs.mode;
            }
            entry.dirty = true;
            self.try_present(id);
            return;
        }

        let _ = FILE_VIEWER_VIEW_KIND;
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
        if let Some(state) = file_state {
            model.apply_file_state(state, Some(&self.client));
        } else {
            if let Some(rs) = reader_state {
                model.mode = rs.mode;
            }
            self.apply_initial_guide_state(&mut model, host_opt, ws_id);
        }
        model.sync_pane_title(id, &self.client);
        self.mounted.insert(
            id,
            MountedPane {
                host_id: host_opt,
                workspace_id: ws_id,
                surface: PaneSurface::new(id),
                model: Box::new(model),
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
        let opts = entry
            .model
            .render(buf, stride, &mut self.text, &self.grammars);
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
        AttachPluginPane, ConfigurePaneSurface, OpenPluginPane, PaneFrameAck, PaneSurfaceTransport,
        PaneThemePalette, PluginPaneOpened, ServiceEventBatch, ServiceEventItem,
        WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
        WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
    };

    use super::*;

    struct MockMediator {
        files: Mutex<HashMap<String, WorkspaceReadFileResponse>>,
        opened_panes: Mutex<Vec<(String, OpenPluginPane)>>,
    }

    impl MockMediator {
        fn with_files(files: HashMap<String, WorkspaceReadFileResponse>) -> Self {
            Self {
                files: Mutex::new(files),
                opened_panes: Mutex::new(Vec::new()),
            }
        }
    }

    impl ExtensionHostMediator for MockMediator {
        fn open_plugin_pane(
            &self,
            plugin_id: &str,
            req: OpenPluginPane,
        ) -> Result<PluginPaneOpened, ProtocolFault> {
            let pane_id = Uuid::new_v4();
            let tab_id = Uuid::new_v4();
            let workspace_id = req.workspace_id.clone().unwrap_or_default();
            let host_id = req.host_id.clone().unwrap_or_default();
            self.opened_panes
                .lock()
                .unwrap()
                .push((plugin_id.to_owned(), req));
            Ok(PluginPaneOpened {
                pane_id: pane_id.to_string(),
                tab_id: tab_id.to_string(),
                workspace_id,
                host_id,
            })
        }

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
    fn code_reader_e2e_unifies_file_links_walkthrough_and_ambient_auto_open() {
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
        let mediator = Arc::new(MockMediator::with_files(files));
        handle.set_mediator(Arc::clone(&mediator) as Arc<dyn ExtensionHostMediator>);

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

        // 1. Background standalone spotlight on a workspace with no mounted pane triggers
        // ambient non-focusing split beside source_pane_id and caches spotlight for attach.
        let bg_ws = Uuid::new_v4();
        let caller_pane = Uuid::new_v4();
        let bg_spot = CodeSpotlight {
            session_id: Uuid::new_v4(),
            workspace_id: Some(bg_ws),
            source_pane_id: Some(caller_pane),
            step_id: None,
            target: CodePointer {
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
            explanation: Some("Entry function".into()),
            dim_surrounding: true,
            updated_unix_ms: 10,
        };
        app.handle_guide_event(
            Some(host_id),
            TOPIC_SPOTLIGHT_CHANGED,
            &serde_json::to_vec(&bg_spot).unwrap(),
        );
        {
            let opened = mediator.opened_panes.lock().unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!(opened[0].0, CODE_READER_PLUGIN_ID);
            assert_eq!(opened[0].1.view_kind, CODE_READER_VIEW_KIND);
            assert_eq!(
                opened[0].1.target,
                corvid_protocol::wire::PaneOpenTarget::ReuseOrSplit as i32
            );
            assert!(!opened[0].1.focus);
            assert_eq!(
                opened[0].1.source_pane_id.as_deref(),
                Some(caller_pane.to_string().as_str())
            );
        }

        // Attaching the newly opened pane consumes the cached standalone spotlight.
        let bg_instance = Uuid::new_v4();
        handle
            .attach_plugin_pane(
                CODE_READER_PLUGIN_ID,
                AttachPluginPane {
                    instance_id: bg_instance.to_string(),
                    host_id: host_id.to_string(),
                    workspace_id: bg_ws.to_string(),
                    tab_id: Uuid::new_v4().to_string(),
                    pane_id: Uuid::new_v4().to_string(),
                    view_kind: CODE_READER_VIEW_KIND.into(),
                    title: None,
                    state_json: Some(opened_state_json(&mediator)),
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
                },
            )
            .unwrap();
        let bg_shm = HostSurfaceShm::create(640, 360).unwrap();
        let bg_layout = bg_shm.layout();
        handle
            .configure_pane_surface(
                CODE_READER_PLUGIN_ID,
                ConfigurePaneSurface {
                    instance_id: bg_instance.to_string(),
                    generation: 1,
                    transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
                    width_px: 640,
                    height_px: 360,
                    scale_factor: 1.0,
                    shm_name: bg_shm.shm_name().to_owned(),
                    stride_bytes: bg_layout.stride_bytes,
                    slot0_offset: bg_layout.slot0_offset,
                    slot1_offset: bg_layout.slot1_offset,
                    total_bytes: bg_layout.total_bytes as u64,
                },
            )
            .unwrap();
        let ev_bg1 = app.events.next().unwrap();
        assert!(app.handle_event(ev_bg1).unwrap());
        let ev_bg2 = app.events.next().unwrap();
        assert!(app.handle_event(ev_bg2).unwrap());
        let bg_frame = recv_frame_for(&server_events, bg_instance);
        assert_eq!(
            bg_frame.status_summary.as_deref(),
            Some("src/main.rs:1-2 (3 lines+)")
        );

        // 2. Unified code_reader handles file-link state attach and binary re-attach.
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
            view_kind: CODE_READER_VIEW_KIND.into(),
            title: Some("Code Reader".into()),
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

        let frame1 = recv_frame_for(&server_events, instance_id);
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

        let mut attach2 = attach_req.clone();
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

        let frame2 = recv_frame_for(&server_events, instance_id);
        assert_eq!(
            frame2.status_summary.as_deref(),
            Some("bin.dat (binary 64B)")
        );

        // 3. Deliver a walkthrough session event on the same workspace and verify switch to Walkthrough view.
        handle.ack_pane_frame(
            CODE_READER_PLUGIN_ID,
            PaneFrameAck {
                instance_id: instance_id.to_string(),
                generation: 1,
                frame_id: frame2.frame_id,
                released_slot: frame2.slot,
            },
        );
        let ack2 = app.events.next().unwrap();
        assert!(app.handle_event(ack2).unwrap());

        let session = ReadingSession {
            session_id: Uuid::new_v4(),
            workspace_id: ws_id,
            source_pane_id: None,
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
        let r_frame2 = recv_frame_for(&server_events, instance_id);
        assert_eq!(
            r_frame2.status_summary.as_deref(),
            Some("Alpha Tour (0/1, follow)")
        );

        drop(app);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }

    fn opened_state_json(mediator: &MockMediator) -> String {
        mediator.opened_panes.lock().unwrap()[0]
            .1
            .state_json
            .clone()
            .expect("auto-open includes state_json")
    }

    fn recv_frame_for(
        server_events: &async_channel::Receiver<ExtensionHostEvent>,
        instance_id: Uuid,
    ) -> corvid_protocol::wire::PresentPaneFrame {
        let target = instance_id.to_string();
        for _ in 0..40 {
            if let Ok(ExtensionHostEvent::PaneFramePresented { frame, .. }) =
                server_events.try_recv()
                && frame.instance_id == target
            {
                return frame;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("expected presented frame for instance {instance_id}");
    }
}
