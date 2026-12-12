use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::mpsc as blocking;
use std::sync::{Arc, Weak};
use std::thread;
#[cfg(test)]
use std::time::Duration;

use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::view_state::ViewStore;
use corvid_presentation::desktop_focus::FocusRequest;
use corvid_protocol::ansi_screen::Screen;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{CloseView, ReorderTab, ViewSelection};

use crate::connection::daemon_prompt::Prompt;

mod daemon;
mod direct;
mod driver;
mod image_cache;
mod model;
mod parked;
mod state;

#[cfg(test)]
mod tests;

pub use model::{
    AttachTarget, DeckActivation, Destination, Grid, Inventory, MAX_INPUT, Ui, WheelTarget,
};
pub use parked::ParkedConnections;

pub(crate) use daemon::connect::prepare_destination;
use daemon::{DaemonDriver, Requests};
use direct::DirectDriver;
use model::{HistoryReply, in_pane, mouse_report_with_pixels, wheel_report_with_pixels};
pub(crate) use model::{MouseAction, MouseButtonCode, MouseEventReport};
#[cfg(test)]
use model::{mouse_report, wheel_report};
use state::{Action, ClipboardWrite, HistoryRead, Shared, Snapshot, TerminalNotificationEvent};

pub type Connection = (
    Session,
    Job,
    mpsc::UnboundedReceiver<Prompt>,
    mpsc::Receiver<DeckActivation>,
);

#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    actions: mpsc::Sender<Action>,
    size: watch::Sender<(u64, u64, Grid)>,
}

#[derive(Clone)]
pub(crate) struct TabReorderView {
    session: Weak<Shared>,
    view_epoch: u64,
    revision: u64,
}

// The reader and SSH relay tasks must outlive any one attached session.
pub(crate) fn session_runtime() -> Result<&'static corvid_async::task::SharedWorker> {
    static RUNTIME: std::sync::OnceLock<std::io::Result<corvid_async::task::SharedWorker>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| corvid_async::task::SharedWorker::new("corvid-desktop-shared"))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("Could not start Desktop connection runtime: {error}"))
}

pub struct Job {
    stop: Option<oneshot::Sender<bool>>,
    thread: thread::JoinHandle<()>,
}

impl Job {
    #[cfg(test)]
    pub(crate) fn delayed_shutdown() -> (Self, blocking::Receiver<bool>, blocking::Sender<()>) {
        let (stop, stopped) = oneshot::channel();
        let (entered, stopping) = blocking::channel();
        let (release, resume) = blocking::channel();
        let thread = thread::spawn(move || {
            let park = stopped.blocking_recv().unwrap();
            entered.send(park).unwrap();
            resume.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        (
            Self {
                stop: Some(stop),
                thread,
            },
            stopping,
            release,
        )
    }

    pub fn stop(&mut self, park: bool) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(park);
        }
    }

    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn join(self) {
        let _ = self.thread.join();
    }
}

/// Companion monitor state and pipe configuration owned by Desktop sessions.
#[derive(Clone)]
pub struct MonitorSettings {
    state: std::path::PathBuf,
    #[cfg(windows)]
    pipe_instance: String,
}

impl MonitorSettings {
    pub fn new(state: std::path::PathBuf) -> Self {
        Self {
            state,
            #[cfg(windows)]
            pipe_instance: "main".into(),
        }
    }

    #[cfg(windows)]
    pub fn with_pipe_instance(mut self, pipe_instance: String) -> Self {
        self.pipe_instance = pipe_instance;
        self
    }

    #[cfg(windows)]
    pub fn pipe_instance(&self) -> &str {
        &self.pipe_instance
    }

    pub fn state_dir(&self) -> &std::path::Path {
        &self.state
    }

    pub fn scope(
        &self,
        endpoint: &corvid_client::ControlEndpoint,
        host: uuid::Uuid,
    ) -> Result<corvid_companion::monitor::Scope> {
        #[cfg(windows)]
        let instance = self.pipe_instance.as_str();
        #[cfg(not(windows))]
        let instance = "main";
        corvid_companion::monitor::Scope::prepare(&self.state, endpoint, host, instance)
    }
}

impl From<std::path::PathBuf> for MonitorSettings {
    fn from(state: std::path::PathBuf) -> Self {
        Self::new(state)
    }
}

impl Session {
    pub fn start(
        destination: Destination,
        settings: impl Into<MonitorSettings>,
        store: ViewStore,
        target: AttachTarget,
        explicit: bool,
        parked: ParkedConnections,
    ) -> Result<Connection> {
        let runtime = session_runtime()?;
        parked.start(runtime);
        let settings = settings.into();
        let state_dir = settings.state_dir().to_path_buf();
        let grid = Grid::new(26, 112);
        let shared = Arc::new(Shared::new(&destination, runtime));
        let (actions, incoming) = mpsc::channel(32);
        let (prompt_sender, prompts) = mpsc::unbounded_channel();
        let (size, sizes) = watch::channel((0, 0, grid));
        let (activation, activations) = mpsc::channel(1);
        let (close, closing) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let state = Arc::clone(&shared);
        let thread = corvid_async::task::worker("corvid-desktop-client", move |runtime| {
            if destination.is_direct() {
                let driver = DirectDriver::new(destination, target, incoming, sizes);
                runtime.block_on(driver::execute(driver, &state, stopped));
                return;
            }
            let target = if matches!(target, AttachTarget::Default) {
                let saved_target = destination.saved_target();
                store
                    .for_target(&saved_target)
                    .or_else(|| store.shared_for_target(&saved_target))
                    .map(AttachTarget::Restore)
                    .unwrap_or(target)
            } else {
                target
            };
            let requests = Requests {
                monitor: settings,
                recorder: match store.recorder() {
                    Ok(recorder) => Some(recorder),
                    Err(error) => {
                        eprintln!("corvid: could not save Desktop views: {error:#}");
                        None
                    }
                },
                view_store: store,
                actions: incoming,
                sizes,
                activation,
                prompts: crate::connection::daemon_prompt::Prompts(prompt_sender),
                host: None,
                terminal: None,
                writer_resume_token: None,
                closing,
                parked,
                attached: None,
                wake_monitor: explicit && matches!(destination, Destination::Ssh(_)),
            };
            let driver =
                DaemonDriver::new(destination, state_dir, target, explicit, requests, close);
            runtime.block_on(driver::execute(driver, &state, stopped));
        })?;
        Ok((
            Self {
                shared,
                actions,
                size,
            },
            Job {
                stop: Some(stop),
                thread,
            },
            prompts,
            activations,
        ))
    }

    pub fn ui(&self) -> Ui {
        self.ui_with_revision().0
    }

    pub(crate) fn remote_host_label(&self) -> Option<String> {
        self.shared.snapshot().ui.remote_host.clone()
    }

    pub fn reconnect_ssh_controls(&self) {
        self.shared.ssh_control_reconnect.send_replace(());
    }

    pub fn ui_with_revision(&self) -> (Ui, u64) {
        let snapshot = self.shared.snapshot();
        let mut ui = (*snapshot.ui).clone();
        ui.changing |= self.shared.view_change.load(Ordering::Acquire);
        (ui, snapshot.revision)
    }

    pub fn matches_view(&self, view_epoch: u64, revision: u64) -> bool {
        let snapshot = self.shared.snapshot();
        snapshot.ui.connected && view_epoch == snapshot.view_epoch && revision == snapshot.revision
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.shared.ui_changed.subscribe()
    }

    pub fn view_changes(&self) -> watch::Receiver<()> {
        self.shared.view_changed.subscribe()
    }

    pub(crate) fn clipboard_changes(&self) -> watch::Receiver<Option<ClipboardWrite>> {
        self.shared.clipboard.subscribe()
    }

    pub(crate) fn notification_changes(
        &self,
    ) -> watch::Receiver<Option<TerminalNotificationEvent>> {
        self.shared.notifications.subscribe()
    }

    pub(crate) fn take_notification(
        &self,
        pane: &str,
    ) -> Option<corvid_protocol::wire::TerminalNotification> {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return None;
        }
        let mut notification = None;
        self.shared.notifications.send_if_modified(|pending| {
            notification = pending.take();
            false
        });
        let notification = notification?;
        let snapshot = self.shared.snapshot();
        (notification.view_epoch == snapshot.view_epoch).then_some(notification.notification)
    }

    pub(crate) fn take_clipboard(&self, pane: &str) -> Option<String> {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return None;
        }
        let mut clipboard = None;
        self.shared.clipboard.send_if_modified(|pending| {
            clipboard = pending.take();
            false
        });
        let clipboard = clipboard?;
        let snapshot = self.shared.snapshot();
        (snapshot.view_epoch == clipboard.view_epoch
            && snapshot.ui.can_write()
            && in_pane(&snapshot.ui, pane)
            && !self.changing(&snapshot))
        .then_some(clipboard.text)
    }

    pub fn screen_changes(&self) -> watch::Receiver<()> {
        self.shared.screen_changed.subscribe()
    }

    pub fn take_evicted_images(&self) -> Vec<Arc<gpui::RenderImage>> {
        self.shared.take_evicted_images()
    }

    pub fn pane_cell_size(&self, pane: &str) -> Option<(u32, u32)> {
        self.shared.snapshot().pane_cell_sizes.get(pane).copied()
    }

    pub fn resolved_image_placements(
        &self,
        pane: &str,
    ) -> Vec<(
        corvid_protocol::wire::TerminalImagePlacement,
        Arc<gpui::RenderImage>,
    )> {
        let snapshot = self.shared.snapshot();
        let active = in_pane(&snapshot.ui, pane);
        if (active && !snapshot.active_screen_ready)
            || (!active && !snapshot.pane_screens.contains_key(pane))
        {
            return Vec::new();
        }
        let Some(placements) = snapshot.pane_images.get(pane) else {
            return Vec::new();
        };
        let Ok(mut cache) = self.shared.images.lock() else {
            return Vec::new();
        };
        placements
            .iter()
            .filter_map(|placement| {
                cache
                    .get(pane, placement.image_id, placement.image_generation)
                    .map(|img| (*placement, img))
            })
            .collect()
    }

    pub fn screen<R>(&self, pane: &str, read: impl FnOnce(&Screen) -> R) -> Option<R> {
        let screen = self.screen_snapshot(pane)?;
        Some(read(&screen))
    }

    pub fn screen_snapshot(&self, pane: &str) -> Option<Arc<Screen>> {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return None;
        }
        snapshot.pane_screens.get(pane).cloned()
    }

    pub fn active_screen_ready(&self, pane: &str) -> bool {
        let snapshot = self.shared.snapshot();
        snapshot.active_screen_ready && in_pane(&snapshot.ui, pane)
    }

    pub fn pointer_shape(&self, pane: &str) -> Option<corvid_protocol::wire::PointerShape> {
        let snapshot = self.shared.snapshot();
        in_pane(&snapshot.ui, pane)
            .then_some(snapshot.meta.pointer_shape)
            .flatten()
    }

    pub fn kitty_keyboard_flags(&self, pane: &str) -> u32 {
        let snapshot = self.shared.snapshot();
        if in_pane(&snapshot.ui, pane) {
            snapshot.meta.kitty_keyboard_flags
        } else {
            0
        }
    }

    pub fn focus_events(&self, pane: &str) -> bool {
        let snapshot = self.shared.snapshot();
        in_pane(&snapshot.ui, pane) && snapshot.meta.focus_events
    }

    pub fn sgr_pixels_mouse(&self, pane: &str) -> bool {
        let snapshot = self.shared.snapshot();
        in_pane(&snapshot.ui, pane) && snapshot.meta.sgr_pixels_mouse
    }

    pub fn dnd_accept_mimes(&self, pane: &str) -> Vec<String> {
        let snapshot = self.shared.snapshot();
        if in_pane(&snapshot.ui, pane) {
            snapshot.meta.dnd_accept_mimes.clone()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn view_epoch(&self) -> u64 {
        self.shared.snapshot().view_epoch
    }

    pub(crate) fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub(crate) fn drain_all_images(&self) -> Vec<Arc<gpui::RenderImage>> {
        self.shared
            .images
            .lock()
            .map(|mut cache| cache.drain_all())
            .unwrap_or_default()
    }

    pub(crate) fn drop_evicted_images(&self, window: &mut gpui::Window) {
        for image in self.take_evicted_images() {
            let _ = window.drop_image(image);
        }
    }

    pub(crate) fn drop_all_images(
        &self,
        mut window: Option<&mut gpui::Window>,
        cx: &mut gpui::App,
    ) {
        for image in self.drain_all_images() {
            cx.drop_image(image, window.as_deref_mut());
        }
    }

    pub(crate) fn dnd_request_changes(&self) -> watch::Receiver<u64> {
        self.shared.dnd_changed.subscribe()
    }

    pub(crate) fn take_dnd_request(
        &self,
        pane: &str,
    ) -> Option<corvid_protocol::wire::TerminalDndRequest> {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return None;
        }
        let mut queue = self.shared.dnd_requests.lock().ok()?;
        while let Some((view_epoch, _)) = queue.front() {
            if *view_epoch != snapshot.view_epoch {
                queue.pop_front();
            } else {
                break;
            }
        }
        let pos = queue.iter().position(|(view_epoch, request)| {
            *view_epoch == snapshot.view_epoch
                && (request.pane_id.is_empty() || request.pane_id == pane)
        })?;
        queue.remove(pos).map(|(_, request)| request)
    }

    pub fn set_preview_tab(&self, tab: Option<&str>) {
        self.shared.preview_tab.send_if_modified(|current| {
            if current.as_deref() == tab {
                return false;
            }
            *current = tab.map(str::to_owned);
            true
        });
    }

    pub fn preview<R>(&self, pane: &str, read: impl FnOnce(&Screen) -> R) -> Option<R> {
        let screen = self.shared.snapshot().pane_screens.get(pane)?.clone();
        Some(read(&screen))
    }

    pub fn history(&self, pane: &str, shell_only: bool) -> Option<oneshot::Receiver<HistoryReply>> {
        let snapshot = self.shared.snapshot();
        if !snapshot.ui.can_write()
            || self.changing(&snapshot)
            || !snapshot.active_screen_ready
            || !in_pane(&snapshot.ui, pane)
        {
            return None;
        }
        let (send, receive) = oneshot::channel();
        self.actions
            .try_send(Action::ReadHistory(HistoryRead {
                view_epoch: snapshot.view_epoch,
                revision: snapshot.revision,
                shell_only,
                reply: send,
            }))
            .ok()?;
        Some(receive)
    }

    pub fn resize(&self, pane: &str, grid: Grid) {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return;
        }
        self.size.send_if_modified(|last| {
            let desired = (snapshot.view_epoch, snapshot.revision, grid);
            let changed = *last != desired;
            *last = desired;
            changed
        });
    }

    pub fn wheel_target(&self, pane: &str) -> Option<(u64, WheelTarget)> {
        let snapshot = self.shared.snapshot();
        if self.changing(&snapshot) {
            return None;
        }
        Some((snapshot.view_epoch, snapshot.wheel_target(pane)?))
    }

    pub fn mouse_tracking(
        &self,
        pane: &str,
    ) -> Option<(u64, corvid_protocol::wire::MouseTrackingMode)> {
        let snapshot = self.shared.snapshot();
        if self.changing(&snapshot) {
            return None;
        }
        Some((snapshot.view_epoch, snapshot.mouse_tracking_mode(pane)?))
    }

    pub fn terminal_colors(&self, pane: &str) -> Option<corvid_protocol::wire::TerminalColors> {
        let snapshot = self.shared.snapshot();
        if !in_pane(&snapshot.ui, pane) {
            return None;
        }
        snapshot.meta.terminal_colors.clone()
    }

    pub fn update_terminal_colors(&self, colors: corvid_protocol::wire::TerminalColors) {
        if corvid_protocol::valid_terminal_colors(&colors) {
            let _ = self.actions.try_send(Action::UpdateTerminalColors(colors));
        }
    }

    pub fn send_wheel(
        &self,
        pane: &str,
        route: (u64, WheelTarget),
        cell: (u16, u16),
        pixel: Option<(u16, u16)>,
        rows: isize,
        modifiers: u8,
    ) {
        let snapshot = self.shared.snapshot();
        if snapshot.view_epoch != route.0 || snapshot.wheel_target(pane) != Some(route.1) {
            return;
        }
        let bytes = match route.1 {
            WheelTarget::Mouse(encoding) => wheel_report_with_pixels(
                encoding,
                snapshot.meta.sgr_pixels_mouse,
                cell,
                pixel,
                rows,
                modifiers,
            ),
            WheelTarget::Cursor { application } => {
                let prefix = if application { b'O' } else { b'[' };
                let key = if rows < 0 { b'A' } else { b'B' };
                Some([0x1b, prefix, key].repeat(rows.unsigned_abs().min(32)))
            }
            _ => None,
        };
        if let Some(bytes) = bytes {
            self.queue_input(&snapshot, pane, bytes, false);
        }
    }

    pub fn send_mouse(
        &self,
        pane: &str,
        route: (u64, WheelTarget),
        report: MouseEventReport,
    ) -> bool {
        let snapshot = self.shared.snapshot();
        if snapshot.view_epoch != route.0 || snapshot.wheel_target(pane) != Some(route.1) {
            return false;
        }
        let WheelTarget::Mouse(encoding) = route.1 else {
            return false;
        };
        let Some(bytes) =
            mouse_report_with_pixels(encoding, snapshot.meta.sgr_pixels_mouse, report)
        else {
            return false;
        };
        self.queue_input(&snapshot, pane, bytes, false)
    }

    pub fn is_changing(&self) -> bool {
        self.changing(&self.shared.snapshot())
    }

    pub fn send(&self, pane: &str, bytes: Vec<u8>, paste: bool) -> bool {
        self.queue_input(&self.shared.snapshot(), pane, bytes, paste)
    }

    pub async fn send_async(&self, pane: &str, bytes: Vec<u8>, paste: bool) -> bool {
        let snapshot = self.shared.snapshot();
        let limit = if paste {
            corvid_core::MAX_PASTE_BYTES
        } else {
            MAX_INPUT
        };
        if !snapshot.ui.can_write()
            || self.changing(&snapshot)
            || !snapshot.active_screen_ready
            || !in_pane(&snapshot.ui, pane)
            || bytes.is_empty()
            || bytes.len() > limit
        {
            return false;
        }
        self.actions
            .send(Action::Input {
                view_epoch: snapshot.view_epoch,
                revision: snapshot.revision,
                bytes,
                paste,
            })
            .await
            .is_ok()
    }

    fn queue_input(&self, snapshot: &Snapshot, pane: &str, bytes: Vec<u8>, paste: bool) -> bool {
        let limit = if paste {
            corvid_core::MAX_PASTE_BYTES
        } else {
            MAX_INPUT
        };
        if !snapshot.ui.can_write()
            || self.changing(snapshot)
            || !snapshot.active_screen_ready
            || !in_pane(&snapshot.ui, pane)
            || bytes.is_empty()
            || bytes.len() > limit
        {
            return false;
        }
        self.actions
            .try_send(Action::Input {
                view_epoch: snapshot.view_epoch,
                revision: snapshot.revision,
                bytes,
                paste,
            })
            .is_ok()
    }

    pub fn select(&self, selection: ViewSelection, open: bool) {
        self.change(Action::Select(selection, open));
    }

    pub fn create(&self, target: Target) {
        self.change(Action::Create(target, None, None));
    }

    pub fn create_agent_by_id(&self, target: Target, provider_id: String) {
        use corvid_protocol::wire::AgentProvider;
        let legacy = match provider_id.as_str() {
            "claude" => Some(AgentProvider::Claude),
            "codex" => Some(AgentProvider::Codex),
            "antigravity" => Some(AgentProvider::Antigravity),
            _ => None,
        };
        self.change(Action::Create(target, legacy, Some(provider_id)));
    }

    pub fn view_revision(&self) -> u64 {
        self.shared.snapshot().revision
    }

    pub fn close(&self, target: CloseView) {
        self.change(Action::Close(target));
    }

    pub fn restart_terminal(&self, location: ViewSelection) {
        self.change(Action::RestartTerminal(location));
    }

    pub(crate) fn tab_reorder_view(&self) -> Option<TabReorderView> {
        let snapshot = self.shared.snapshot();
        (snapshot.ui.can_reorder_tabs() && !self.changing(&snapshot)).then(|| TabReorderView {
            session: Arc::downgrade(&self.shared),
            view_epoch: snapshot.view_epoch,
            revision: snapshot.revision,
        })
    }

    pub(crate) fn reorder_tab(
        &self,
        view: &TabReorderView,
        workspace_id: String,
        tab_id: String,
        placement: Placement,
    ) {
        let snapshot = self.shared.snapshot();
        if !view.session.ptr_eq(&Arc::downgrade(&self.shared))
            || view.view_epoch != snapshot.view_epoch
            || view.revision != snapshot.revision
            || !snapshot.ui.can_reorder_tabs()
            || self.changing(&snapshot)
            || snapshot
                .ui
                .selected
                .as_ref()
                .is_none_or(|active| active.workspace_id != workspace_id)
        {
            return;
        }
        let _ = self.actions.try_send(Action::ReorderTab {
            view_epoch: view.view_epoch,
            command: ReorderTab {
                expected_view_revision: Some(view.revision),
                workspace_id,
                tab_id,
                placement: Some(placement),
            },
        });
    }

    pub fn rename_tab(&self, name: String, revision: u64) {
        self.change(Action::Rename(corvid_protocol::wire::RenameView {
            expected_view_revision: Some(revision),
            pane: false,
            name,
        }));
    }

    pub fn disconnect_others(&self, revision: u64) {
        if self.ui().session_clients_supported {
            self.change(Action::DisconnectOthers(revision));
        }
    }

    pub fn commit_navigation(&self) {
        let _ = self.actions.try_send(Action::CommitNavigation);
    }

    pub fn upgrade_daemon(&self) {
        let _ = self.actions.try_send(Action::UpgradeDaemon);
    }

    pub fn focus_agent(&self, request: FocusRequest) {
        if let Err(error) = self.actions.try_send(Action::FocusAgent(request))
            && let Action::FocusAgent(request) = error.into_inner()
        {
            let _ = request
                .result
                .send(Err("Desktop is busy. Try again.".into()));
        }
    }

    fn changing(&self, snapshot: &Snapshot) -> bool {
        snapshot.ui.changing || self.shared.view_change.load(Ordering::Acquire)
    }

    fn change(&self, action: Action) {
        let snapshot = self.shared.snapshot();
        if !snapshot.ui.can_write() || self.changing(&snapshot) {
            return;
        }
        let Some(reservation) = self.shared.reserve_view_change() else {
            return;
        };
        if self
            .actions
            .try_send(Action::Change {
                action: Box::new(action),
                view_epoch: snapshot.view_epoch,
                reservation,
            })
            .is_ok()
        {
            self.shared.ui_changed.send_replace(());
        }
    }
}
