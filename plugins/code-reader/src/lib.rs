pub mod canvas;
pub mod syntax;
pub mod viewer;

use std::collections::HashMap;

use anyhow::Result;
use corvid_plugin_sdk::{
    FILE_VIEWER_VIEW_KIND, FileViewerState, HostClient, HostEvent, HostEventReceiver,
    OpenPluginPaneRequest, PaneAttachInfo, PaneHostEvent, PaneOpenTarget, PaneSurface,
    PluginPermission,
};
use uuid::Uuid;

use crate::canvas::TextRenderer;
use crate::syntax::GrammarPackRegistry;
use crate::viewer::{FileViewerModel, ViewerAction};

pub const CODE_READER_PLUGIN_ID: &str = "corvid.code-reader";
pub const CODE_READER_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::UiPane,
    PluginPermission::UiCommands,
    PluginPermission::ReadWorkspaceFiles,
    PluginPermission::ReadWorkspaceGit,
];

struct MountedViewer {
    surface: PaneSurface,
    model: FileViewerModel,
    dirty: bool,
}

pub struct CodeReaderApp {
    client: HostClient,
    events: HostEventReceiver,
    text: TextRenderer,
    grammars: GrammarPackRegistry,
    mounted: HashMap<Uuid, MountedViewer>,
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
            HostEvent::Pane(pane_event) => self.handle_pane_event(pane_event),
            _ => {}
        }
        Ok(true)
    }

    fn handle_pane_event(&mut self, event: PaneHostEvent) {
        match event {
            PaneHostEvent::Attached(info) => self.on_attached(info),
            PaneHostEvent::ConfigureSurface(cfg) => {
                let id = cfg.instance_id;
                if let Some(entry) = self.mounted.get_mut(&id) {
                    entry.model.width_px = cfg.width_px;
                    entry.model.height_px = cfg.height_px;
                    entry.model.scale_factor = cfg.scale_factor.max(1.0);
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
                let action = self
                    .mounted
                    .get_mut(&instance_id)
                    .map(|entry| entry.model.handle_input(event))
                    .unwrap_or(ViewerAction::None);
                match action {
                    ViewerAction::None => {}
                    ViewerAction::Redraw => self.mark_dirty_and_present(instance_id),
                    ViewerAction::CopyText(text) => {
                        let _ = self.client.set_pane_clipboard(instance_id, text);
                        self.mark_dirty_and_present(instance_id);
                    }
                    ViewerAction::Reload => {
                        if let Some(entry) = self.mounted.get_mut(&instance_id) {
                            entry.model.load_file(&self.client, false);
                            entry.dirty = true;
                        }
                        self.try_present(instance_id);
                    }
                    ViewerAction::LoadMore => {
                        if let Some(entry) = self.mounted.get_mut(&instance_id) {
                            entry.model.load_file(&self.client, true);
                            entry.dirty = true;
                        }
                        self.try_present(instance_id);
                    }
                }
            }
            PaneHostEvent::Detached { instance_id } => {
                self.mounted.remove(&instance_id);
            }
        }
    }

    fn on_attached(&mut self, info: PaneAttachInfo) {
        let parsed_state = info
            .state_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<FileViewerState>(json).ok());
        let id = info.instance_id;
        if let Some(entry) = self.mounted.get_mut(&id) {
            entry.model.theme = info.theme;
            if let Some(state) = parsed_state {
                entry.model.apply_state(state);
                entry.model.load_file(&self.client, false);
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
            MountedViewer {
                surface: PaneSurface::new(id),
                model,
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

    use corvid_extension_host::{
        ExtensionHostEvent, ExtensionHostMediator, ExtensionRegistry, ExtensionServer,
        HostSurfaceShm, PluginManifest, PluginTrust, discover_in_dirs,
    };
    use corvid_protocol::ProtocolFault;
    use corvid_protocol::wire::{
        AttachPluginPane, ConfigurePaneSurface, PaneFrameAck, PaneSurfaceTransport,
        PaneThemePalette, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
        WorkspaceListDirRequest, WorkspaceListDirResponse, WorkspaceReadFileRequest,
        WorkspaceReadFileResponse,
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

        // Process Attached + ConfigureSurface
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

        // Ack frame1 so re-attach can present frame2.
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

        // Re-attach same pane with binary file.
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

        drop(app);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
