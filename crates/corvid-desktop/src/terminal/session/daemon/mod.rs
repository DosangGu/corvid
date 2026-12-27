use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use super::focus::{FocusReply, FocusRequest};
use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::{Instant, timeout};
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::view_state::{Recorder, Target as SavedTarget, ViewStore};
use corvid_client::{ControlEndpoint, InteractiveConnection, RemoteHost, SshRetry};
use corvid_protocol::ansi_screen::Decoder;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    CreateView, DisconnectWorkspaceClients, FocusViewTerminal, FrameApplied, InputChunk,
    LaunchCommand, PasteBegin, PasteChunk, PasteEnd, ReadTerminalHistory, ResizeViewport,
    RouteToken, SelectView, SetPreviewTab, ViewSelection,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, Frame, GRACEFUL_DETACH_CAPABILITY, ProtocolFault, RenderFrame,
    TERMINAL_HISTORY_CAPABILITY, decode_envelope,
};
use uuid::Uuid;

pub(super) mod connect;
mod inventory_watch;

use super::driver::{DriverCapabilities, DriverExit, DriverSink, SessionDriver};
use super::model::{
    AttachTarget, Destination, Grid, HistoryReply, PluginFocusActivation, validate_history,
};
use super::parked::ParkedConnections;
use super::state::{
    Action, CreateLaunch, HistoryRead, Shared, ViewChange, apply_active_screen_state,
    publish_attached_view,
};
use crate::connection::daemon_prompt::Prompts;
use crate::connection::{local_bootstrap, remote_bootstrap};
use connect::{
    AttachOutcome, AttachedSession, attach_session, envelope, run_reconnecting, valid_route,
    validate_selection,
};
use inventory_watch::InventoryWatch;

const INPUT_CHUNK: usize = 8192;
const DETACH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING_TAB_REORDERS: usize = 32;
const MAX_PENDING_RESIZE_INPUT: usize = 16;
const VIEW_CHANGE_RENDER_WAIT: Duration = Duration::from_millis(50);

pub(super) struct DaemonDriver {
    destination: Destination,
    target: AttachTarget,
    explicit: bool,
    requests: Option<Requests>,
    ssh: bool,
    restoring: bool,
    close: Option<oneshot::Sender<bool>>,
}

impl DaemonDriver {
    pub(super) fn new(
        destination: Destination,
        target: AttachTarget,
        explicit: bool,
        requests: Requests,
        close: oneshot::Sender<bool>,
    ) -> Self {
        let ssh = matches!(destination, Destination::Ssh(_));
        let restoring = matches!(target, AttachTarget::Restore(_));
        Self {
            destination,
            target,
            explicit,
            requests: Some(requests),
            ssh,
            restoring,
            close: Some(close),
        }
    }
}

impl SessionDriver for DaemonDriver {
    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities::default()
    }

    async fn run(
        &mut self,
        sink: &DriverSink,
        mut stopped: oneshot::Receiver<bool>,
    ) -> Result<String> {
        let requests = self
            .requests
            .take()
            .context("daemon driver started more than once")?;
        let close = self.close.take();
        let client = run_reconnecting(
            self.destination.clone(),
            self.target.clone(),
            self.explicit,
            requests,
            &sink.0,
        );
        corvid_async::pin!(client);
        corvid_async::select! {
            result = &mut client => result,
            park = &mut stopped => {
                if let Some(close) = close {
                    let _ = close.send(park.unwrap_or(false));
                }
                if timeout(DETACH_TIMEOUT, &mut client).await.is_err() {
                    eprintln!("Timed out waiting for Desktop detach");
                }
                Ok("Detached from Corvid.".into())
            }
        }
    }

    fn exit_state(&self, result: Result<String>) -> DriverExit {
        let ssh_offline = self.ssh
            && result.as_ref().is_err_and(|error| {
                SshRetry::is_transient(error)
                    || error.downcast_ref::<ProtocolFault>().is_some_and(|fault| {
                        matches!(
                            fault.code.as_str(),
                            "AuthenticationRequired" | "HostKeyRequired" | "HostMismatch"
                        )
                    })
            });
        let restore_unavailable = self.restoring
            && result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<ProtocolFault>())
                .is_some_and(|fault| {
                    matches!(
                        fault.code.as_str(),
                        "NoTerminal" | "TargetGone" | "SavedWorkspaceGone" | "WorkspaceBusy"
                    )
                });
        let message = match result {
            Ok(message) => message,
            Err(error) => crate::error_format::format_desktop_error(&error),
        };
        DriverExit {
            closed_view: false,
            ssh_offline,
            restore_unavailable,
            message,
        }
    }
}

pub(super) struct Requests {
    pub(super) recorder: Option<Recorder>,
    pub(super) view_store: ViewStore,
    pub(super) actions: mpsc::Receiver<Action>,
    pub(super) sizes: watch::Receiver<(u64, u64, Grid)>,
    pub(super) activation: mpsc::Sender<PluginFocusActivation>,
    pub(super) prompts: Prompts,
    pub(super) host: Option<String>,
    pub(super) terminal: Option<String>,
    pub(super) writer_resume_token: Option<Uuid>,
    pub(super) closing: oneshot::Receiver<bool>,
    pub(super) parked: ParkedConnections,
    pub(super) attached: Option<oneshot::Sender<()>>,
}

struct Client<'a> {
    recorder: Option<&'a Recorder>,
    record_navigation: bool,
    saved_target: SavedTarget,
    link: InteractiveConnection,
    endpoint: ControlEndpoint,
    plugin_focus_result: Option<FocusReply>,
    shared: &'a Shared,
    selected: ViewSelection,
    route: RouteToken,
    resize_base_revision: u64,
    grid: Grid,
    cell_size_supported: bool,
    parser: Decoder,
    applied: Option<(u64, u64)>,
    sequence: u64,
    pending: Option<Pending>,
    queued_change: Option<QueuedChange>,
    pending_resize_input: VecDeque<(Vec<u8>, bool)>,
    pending_resize_input_bytes: usize,
    pending_tab_reorders: VecDeque<(String, Instant)>,
    view_change: Option<ViewChange>,
    deferred_view_publish: Option<DeferredViewPublish>,
    activation: mpsc::Sender<PluginFocusActivation>,
    history: Option<HistoryRequest>,
    queued_history: Option<HistoryRead>,
    next_history: Instant,
    preview_tab_req: Option<String>,
}

struct HistoryRequest {
    id: String,
    revision: u64,
    deadline: Instant,
    reply: oneshot::Sender<HistoryReply>,
}

struct Pending {
    id: String,
    deadline: Instant,
    kind: Operation,
}

struct QueuedChange {
    action: Action,
    view_epoch: u64,
}

struct DeferredViewPublish {
    deadline: Instant,
    finish_plugin_focus: bool,
}

enum Operation {
    Rename,
    View,
    CreatePluginPane(Option<oneshot::Sender<Result<ViewSelection, ProtocolFault>>>),
    UpdatePluginPane,
    RearrangeTabPanes,
    SetTabAutoTitle,
    Close,
    RestartTerminal(ViewSelection),
    Resize { requested_cell_size: bool },
    DisconnectOthers,
}

pub(super) async fn run(
    destination: Destination,
    target: AttachTarget,
    explicit: bool,
    Requests {
        recorder,
        view_store,
        actions,
        sizes,
        activation,
        prompts,
        host,
        terminal,
        writer_resume_token,
        closing,
        parked,
        attached: attach_ready,
    }: &mut Requests,
    shared: &Arc<Shared>,
) -> Result<String> {
    let AttachedSession {
        endpoint,
        link,
        host,
        epoch,
        selected,
        route,
        grid,
        record_navigation,
    } = match Box::pin(attach_session(
        &destination,
        target,
        explicit,
        view_store,
        sizes,
        prompts,
        host,
        terminal,
        writer_resume_token,
        parked,
        shared,
    ))
    .await?
    {
        AttachOutcome::Attached(session) => *session,
        AttachOutcome::Finished(message) => return Ok(message),
    };
    let resize_base_revision = route.view_revision;
    let mut client = Client {
        recorder: recorder.as_ref(),
        record_navigation,
        saved_target: destination.saved_target(),
        link,
        endpoint: endpoint.clone(),
        plugin_focus_result: None,
        shared,
        selected,
        route,
        resize_base_revision,
        grid,
        cell_size_supported: true,
        parser: Decoder::new(grid.rows, grid.cols),
        applied: None,
        sequence: 0,
        pending: None,
        queued_change: None,
        pending_resize_input: VecDeque::new(),
        pending_resize_input_bytes: 0,
        pending_tab_reorders: VecDeque::new(),
        view_change: None,
        deferred_view_publish: None,
        activation: activation.clone(),
        history: None,
        queued_history: None,
        next_history: Instant::now(),
        preview_tab_req: None,
    };
    client.publish_view();
    if let Some(attached) = attach_ready.take() {
        let _ = attached.send(());
    }
    let mut inventory = InventoryWatch::start(endpoint.clone(), host, epoch, Arc::clone(shared))?;
    let mut preview_tabs = shared.preview_tab.subscribe();
    let keep_connection = loop {
        let deferred_deadline = client
            .deferred_view_publish
            .as_ref()
            .map(|deferred| deferred.deadline);
        let deferred_sleep = async {
            if let Some(deadline) = deferred_deadline {
                let delay = deadline.saturating_duration_since(Instant::now());
                corvid_async::time::sleep(delay).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let tick_deadline = client.next_tick_deadline();
        let tick_sleep = async {
            if let Some(deadline) = tick_deadline {
                let delay = deadline.saturating_duration_since(Instant::now());
                corvid_async::time::sleep(delay).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        corvid_async::select! {
            close = &mut *closing => break close.unwrap_or(false),
            _ = deferred_sleep => {
                client.flush_deferred_view_publish();
                let size = *sizes.borrow();
                client.maybe_resize(size).await?;
            }
            frame = client.link.receive() => {
                if let Some(message) = client.receive(frame?).await? {
                    return Ok(message);
                }
                let size = *sizes.borrow();
                client.maybe_resize(size).await?;
            }
            Ok(()) = sizes.changed() => {
                let size = *sizes.borrow_and_update();
                client.maybe_resize(size).await?;
            }
            action = actions.recv() => match action {
                Some(Action::UpgradeDaemon) => {
                    let upgrade_host = client.link.session().host_id.clone();
                    let upgrade_epoch = client.link.session().server_epoch.clone();
                    let running_version = client.link.session().daemon_version.clone();
                    let progress = |msg: &str| {
                        let msg = msg.to_owned();
                        shared.update_ui(move |ui| ui.message = msg);
                    };
                    let outcome = match &client.endpoint {
                        ControlEndpoint::Local(_) => {
                            local_bootstrap::upgrade_connected(
                                &upgrade_host,
                                &upgrade_epoch,
                                prompts,
                                progress,
                            )
                            .await
                            .map(|()| true)
                        }
                        ControlEndpoint::Ssh(alias) => {
                            remote_bootstrap::upgrade_connected(
                                &RemoteHost::Ssh(alias.clone()),
                                &upgrade_host,
                                running_version.as_deref(),
                                prompts,
                                progress,
                            )
                            .await
                        }
                        ControlEndpoint::Wsl(distribution) => {
                            remote_bootstrap::upgrade_connected(
                                &RemoteHost::Wsl(distribution.clone()),
                                &upgrade_host,
                                running_version.as_deref(),
                                prompts,
                                progress,
                            )
                            .await
                        }
                    };
                    match outcome {
                        Ok(true) => {
                            shared.update_ui(|ui| ui.endpoint = None);
                            return Err(ProtocolFault::new(
                                "DaemonUnavailable",
                                "Reconnecting after daemon upgrade…",
                            )
                            .into());
                        }
                        Ok(false) => {}
                        Err(error) => {
                            let detail = crate::error_format::format_desktop_error(&error);
                            shared.update_ui(move |ui| ui.message = detail);
                        }
                    }
                }
                Some(action) => {
                    client.action(action).await?;
                    if client.pending.is_none() {
                        let size = *sizes.borrow();
                        client.maybe_resize(size).await?;
                    }
                }
                None => break false,
            },
            Ok(()) = preview_tabs.changed() => {
                let tab_id = preview_tabs.borrow_and_update().clone();
                client.set_preview_tab(tab_id).await?;
            }
            _ = tick_sleep => {
                let size = *sizes.borrow();
                client.tick(size).await?;
            }
            _ = &mut inventory.finished => bail!("workspace synchronization stopped"),
        }
        if client.pending.is_none()
            && client.deferred_view_publish.is_none()
            && client.queued_change.is_none()
        {
            client.view_change = None;
        }
    };
    let keep_connection = keep_connection
        && client
            .link
            .session()
            .capabilities
            .iter()
            .any(|cap| cap == corvid_protocol::PARK_TERMINAL_CAPABILITY);
    match Box::pin(timeout(DETACH_TIMEOUT, client.detach(keep_connection))).await {
        Ok(Ok(true)) => parked.insert(destination, endpoint, client.link).await,
        Ok(Ok(false)) => {}
        Ok(Err(error)) => eprintln!("Desktop detach was not acknowledged: {error:#}"),
        Err(_) => eprintln!("Timed out waiting for Desktop detach"),
    }
    Ok("Detached from Corvid.".into())
}

impl Client<'_> {
    async fn detach(&mut self, keep_connection: bool) -> Result<bool> {
        if !self
            .link
            .session()
            .capabilities
            .iter()
            .any(|cap| cap == GRACEFUL_DETACH_CAPABILITY)
        {
            return Ok(false);
        }
        let id = self
            .link
            .send(Body::GracefulDetach(
                corvid_protocol::wire::GracefulDetach { keep_connection },
            ))
            .await?;
        loop {
            let Frame::Structured(payload) = self.link.receive().await? else {
                continue;
            };
            let reply = decode_envelope(&payload)?;
            self.link.session().validate_scope(&reply)?;
            if reply.request_id.as_deref() == Some(id.as_str()) {
                return match reply.body {
                    Some(Body::Pong(_)) if keep_connection => Ok(true),
                    Some(Body::Detach(_)) => Ok(false),
                    Some(Body::Error(fault)) => Err(ProtocolFault::from_wire(&fault).into()),
                    _ => bail!("unexpected daemon detach response"),
                };
            }
        }
    }
    fn record_view(&self) {
        if self.record_navigation
            && let Some(recorder) = self.recorder
        {
            recorder.record(
                self.saved_target.clone(),
                &self.link.session().host_id,
                &self.selected,
            );
        }
    }

    fn has_user_view_change(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| !matches!(pending.kind, Operation::Resize { .. }))
            || self.queued_change.is_some()
    }

    fn is_resize_pending(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, Operation::Resize { .. }))
    }

    fn clear_pending_resize_input(&mut self) {
        self.pending_resize_input.clear();
        self.pending_resize_input_bytes = 0;
    }

    fn push_pending_resize_input(&mut self, bytes: Vec<u8>, paste: bool) {
        if self.pending_resize_input.len() >= MAX_PENDING_RESIZE_INPUT
            || self.pending_resize_input_bytes.saturating_add(bytes.len())
                > corvid_core::MAX_PASTE_BYTES
        {
            return;
        }
        self.pending_resize_input_bytes += bytes.len();
        self.pending_resize_input.push_back((bytes, paste));
    }

    async fn flush_pending_resize_input(&mut self) -> Result<()> {
        if self.pending.is_some() || self.deferred_view_publish.is_some() || self.applied.is_none()
        {
            return Ok(());
        }
        while let Some((bytes, paste)) = self.pending_resize_input.pop_front() {
            self.pending_resize_input_bytes =
                self.pending_resize_input_bytes.saturating_sub(bytes.len());
            self.input(bytes, paste).await?;
        }
        Ok(())
    }

    fn publish_resize_revision(&mut self) {
        let changing = self.has_user_view_change();
        let release = (!changing).then(|| self.view_change.take()).flatten();
        let cell_size = (self.grid.cell_width_px > 0 && self.grid.cell_height_px > 0)
            .then_some((self.grid.cell_width_px, self.grid.cell_height_px));
        self.shared.publish_resize_revision_releasing(
            release,
            self.selected.pane_id.clone(),
            changing,
            self.route.view_revision,
            cell_size,
        );
    }

    fn publish_view(&mut self) {
        self.record_view();
        let selected = self.selected.clone();
        let terminal_id = self.route.terminal_id.clone();
        let changing = self.has_user_view_change();
        let release = (!changing).then(|| self.view_change.take()).flatten();
        let revision = self.route.view_revision;
        let cell_size = (self.grid.cell_width_px > 0 && self.grid.cell_height_px > 0)
            .then_some((self.grid.cell_width_px, self.grid.cell_height_px));
        let images = Arc::clone(&self.shared.images);
        self.shared.publish_view_releasing(release, move |state| {
            publish_attached_view(
                state,
                &images,
                selected,
                terminal_id,
                changing,
                revision,
                cell_size,
            );
        });
    }

    fn finish_deferred_view_publish(&mut self, clear_select_input: bool) {
        let Some(deferred) = self.deferred_view_publish.take() else {
            return;
        };
        if clear_select_input {
            self.shared.clear_pending_select_input();
        }
        self.publish_view();
        if deferred.finish_plugin_focus {
            self.finish_plugin_focus(true);
        }
    }

    fn flush_deferred_view_publish(&mut self) {
        self.finish_deferred_view_publish(true);
    }

    async fn flush_pending_select_input(&mut self) -> Result<()> {
        if self.pending.is_some() || self.deferred_view_publish.is_some() || self.applied.is_none()
        {
            return Ok(());
        }
        let queued = self
            .shared
            .take_pending_select_input(&self.selected.pane_id);
        for (bytes, paste) in queued {
            self.input(bytes, paste).await?;
        }
        Ok(())
    }

    fn publish_view_with_screen(
        &mut self,
        screen: Arc<corvid_protocol::ansi_screen::Screen>,
        meta: corvid_protocol::TerminalFrameMeta,
    ) {
        self.record_view();
        let selected = self.selected.clone();
        let pane_id = selected.pane_id.clone();
        let terminal_id = self.route.terminal_id.clone();
        let changing = self.has_user_view_change();
        let release = (!changing).then(|| self.view_change.take()).flatten();
        let revision = self.route.view_revision;
        let cell_size = (self.grid.cell_width_px > 0 && self.grid.cell_height_px > 0)
            .then_some((self.grid.cell_width_px, self.grid.cell_height_px));
        let images = Arc::clone(&self.shared.images);
        self.shared.publish_view_releasing(release, move |state| {
            publish_attached_view(
                state,
                &images,
                selected,
                terminal_id,
                changing,
                revision,
                cell_size,
            );
            apply_active_screen_state(state, &images, pane_id, screen, meta, cell_size);
        });
    }

    async fn set_preview_tab(&mut self, tab_id: Option<String>) -> Result<()> {
        let id = self
            .link
            .send(Body::SetPreviewTab(SetPreviewTab {
                expected_view_revision: Some(self.route.view_revision),
                tab_id,
            }))
            .await?;
        self.preview_tab_req = Some(id);
        Ok(())
    }

    fn next_tick_deadline(&self) -> Option<Instant> {
        earliest_tick_deadline(
            self.history.as_ref().map(|history| history.deadline),
            self.pending_tab_reorders
                .front()
                .map(|(_, deadline)| *deadline),
            (self.history.is_none() && self.queued_history.is_some()).then_some(self.next_history),
            self.pending.as_ref().map(|pending| pending.deadline),
        )
    }

    async fn tick(&mut self, (view_epoch, revision, grid): (u64, u64, Grid)) -> Result<()> {
        let now = Instant::now();
        if let Some(history) = &self.history {
            ensure!(now < history.deadline, "daemon terminal history timed out");
        }
        if let Some((_, deadline)) = self.pending_tab_reorders.front() {
            ensure!(now < *deadline, "daemon tab reorder timed out");
        }
        if self.history.is_none()
            && now >= self.next_history
            && let Some(read) = self.queued_history.take()
        {
            self.read_history(read).await?;
        }
        if let Some(pending) = &self.pending {
            ensure!(now < pending.deadline, "daemon view change timed out");
        } else {
            self.maybe_resize((view_epoch, revision, grid)).await?;
        }
        Ok(())
    }

    async fn maybe_resize(&mut self, (view_epoch, revision, grid): (u64, u64, Grid)) -> Result<()> {
        if self.pending.is_none()
            && self.deferred_view_publish.is_none()
            && !self.route.terminal_id.is_empty()
            && self.matches_view(view_epoch, revision)
            && !self.grid.matches_viewport(grid, self.cell_size_supported)
        {
            self.resize(grid).await?;
        }
        Ok(())
    }

    fn is_compatible_revision(&self, revision: u64) -> bool {
        (self.resize_base_revision..=self.route.view_revision).contains(&revision)
    }

    fn matches_view(&self, view_epoch: u64, revision: u64) -> bool {
        self.is_compatible_revision(revision) && view_epoch == self.shared.snapshot().view_epoch
    }

    async fn action(&mut self, action: Action) -> Result<()> {
        let action = match action {
            Action::Change {
                action,
                view_epoch,
                reservation,
            } => {
                if view_epoch != self.shared.snapshot().view_epoch {
                    return Ok(());
                }
                if self.pending.is_none() && self.deferred_view_publish.is_some() {
                    self.finish_deferred_view_publish(false);
                }
                if self.is_resize_pending() && self.queued_change.is_none() {
                    self.view_change = Some(reservation);
                    self.queued_change = Some(QueuedChange {
                        action: *action,
                        view_epoch,
                    });
                    return Ok(());
                }
                if self.pending.is_some() {
                    return Ok(());
                }
                self.view_change = Some(reservation);
                let mut action = *action;
                let _ = restamp_change_revision(
                    &mut action,
                    self.resize_base_revision,
                    self.route.view_revision,
                );
                if matches!(
                    action,
                    Action::Select(..)
                        | Action::Create(..)
                        | Action::CreatePluginPane { .. }
                        | Action::UpdatePluginPane(..)
                        | Action::RearrangeTabPanes(..)
                        | Action::SetTabAutoTitle(..)
                        | Action::Close(_)
                        | Action::RestartTerminal(_)
                ) {
                    self.clear_pending_resize_input();
                }
                action
            }
            action => action,
        };
        self.dispatch_action(action).await
    }

    async fn drain_queued_change(&mut self) -> Result<()> {
        let Some(mut queued) = self.queued_change.take() else {
            return Ok(());
        };
        if queued.view_epoch == self.shared.snapshot().view_epoch
            && restamp_change_revision(
                &mut queued.action,
                self.resize_base_revision,
                self.route.view_revision,
            )
        {
            if matches!(
                queued.action,
                Action::Select(..)
                    | Action::Create(..)
                    | Action::CreatePluginPane { .. }
                    | Action::UpdatePluginPane(..)
                    | Action::RearrangeTabPanes(..)
                    | Action::SetTabAutoTitle(..)
                    | Action::Close(_)
                    | Action::RestartTerminal(_)
            ) {
                self.clear_pending_resize_input();
            }
            self.dispatch_action(queued.action).await?;
        } else {
            self.shared.clear_pending_select_input();
            self.shared
                .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
        }
        Ok(())
    }

    async fn dispatch_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Change { .. } => unreachable!("view change already unwrapped"),
            Action::FocusTerminal(request) => self.focus_from_plugin(request).await?,
            Action::CommitNavigation => {
                self.record_navigation = true;
                self.record_view();
            }
            Action::UpgradeDaemon => {}

            Action::Rename(target) => {
                self.request(Body::RenameView(target), Operation::Rename)
                    .await?;
            }
            Action::ReorderTab {
                view_epoch,
                mut command,
            } => {
                if command
                    .expected_view_revision
                    .is_some_and(|revision| self.matches_view(view_epoch, revision))
                    && self.pending_tab_reorders.len() < MAX_PENDING_TAB_REORDERS
                {
                    command.expected_view_revision = Some(self.route.view_revision);
                    let id = self.link.send(Body::ReorderTab(command)).await?;
                    self.pending_tab_reorders
                        .push_back((id, Instant::now() + COMMAND_TIMEOUT));
                }
            }
            Action::DisconnectOthers(revision) => {
                self.request(
                    Body::DisconnectWorkspaceClients(DisconnectWorkspaceClients {
                        expected_view_revision: Some(revision),
                    }),
                    Operation::DisconnectOthers,
                )
                .await?;
            }
            Action::ReadHistory(read) => {
                if self.history.is_some() || Instant::now() < self.next_history {
                    self.queued_history = Some(read);
                } else {
                    self.queued_history = None;
                    self.read_history(read).await?;
                }
            }
            Action::Input {
                view_epoch,
                revision,
                bytes,
                paste,
            } if self.pending.is_none()
                && self.deferred_view_publish.is_none()
                && !self.route.terminal_id.is_empty()
                && self.applied.is_some()
                && self.matches_view(view_epoch, revision) =>
            {
                self.input(bytes, paste).await?;
            }
            Action::Input {
                view_epoch,
                revision,
                bytes,
                paste,
            } if (self.is_resize_pending()
                || (self.pending.is_none()
                    && self.deferred_view_publish.is_none()
                    && self.applied.is_none()))
                && !self.route.terminal_id.is_empty()
                && self.queued_change.is_none()
                && self.matches_view(view_epoch, revision) =>
            {
                self.push_pending_resize_input(bytes, paste);
            }
            Action::Input { .. } => {}
            Action::UpdateTerminalColors(colors) => {
                if !self.route.terminal_id.is_empty()
                    && self
                        .link
                        .session()
                        .capabilities
                        .iter()
                        .any(|cap| cap == corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY)
                    && corvid_protocol::valid_terminal_colors(&colors)
                {
                    let _ = self
                        .link
                        .send(Body::UpdateTerminalColors(
                            corvid_protocol::wire::UpdateTerminalColors {
                                route_token: Some(self.route.clone()),
                                terminal_colors: Some(colors),
                            },
                        ))
                        .await?;
                }
            }
            Action::Select(selection, open) => self.select(selection, open, None).await?,
            Action::Create(target, launch) => self.create(target, launch).await?,
            Action::CreatePluginPane {
                target,
                plugin_pane,
                reply,
            } => {
                self.create_plugin_pane(target, plugin_pane, reply).await?;
            }
            Action::UpdatePluginPane(update) => self.update_plugin_pane(update).await?,
            Action::RearrangeTabPanes(mut cmd) => {
                if !self.shared.snapshot().ui.plugin_panes_supported {
                    self.shared
                        .update_ui_releasing(self.view_change.take(), |ui| {
                            ui.changing = false;
                            ui.message = "Rearranging panes requires a newer Corvid daemon.".into();
                        });
                    return Ok(());
                }
                if cmd.expected_view_revision.is_none() {
                    cmd.expected_view_revision = Some(self.route.view_revision);
                }
                self.request(Body::RearrangeTabPanes(cmd), Operation::RearrangeTabPanes)
                    .await?;
            }
            Action::SetTabAutoTitle(mut cmd) => {
                if !self.shared.snapshot().ui.plugin_panes_supported {
                    self.shared
                        .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
                    return Ok(());
                }
                if cmd.expected_view_revision.is_none() {
                    cmd.expected_view_revision = Some(self.route.view_revision);
                }
                self.request(Body::SetTabAutoTitle(cmd), Operation::SetTabAutoTitle)
                    .await?;
            }
            Action::Close(target) => {
                self.request(Body::CloseView(target), Operation::Close)
                    .await?
            }
            Action::RestartTerminal(location) => {
                self.request(
                    Body::RestartTerminal(corvid_protocol::wire::RestartTerminal {
                        expected_view_revision: Some(self.route.view_revision),
                        location: Some(location.clone()),
                    }),
                    Operation::RestartTerminal(location),
                )
                .await?;
            }
            Action::ResizePane { .. } => {}
        }
        Ok(())
    }

    async fn read_history(&mut self, read: HistoryRead) -> Result<()> {
        let HistoryRead {
            view_epoch,
            revision,
            shell_only,
            reply,
        } = read;
        if reply.is_closed() {
            return Ok(());
        }
        let available = self
            .link
            .session()
            .capabilities
            .iter()
            .any(|name| name == TERMINAL_HISTORY_CAPABILITY);
        let error = if !available {
            Some("This daemon does not support terminal history.")
        } else if self.pending.is_some()
            || self.deferred_view_publish.is_some()
            || !self.matches_view(view_epoch, revision)
        {
            Some("The terminal view changed. Open history again.")
        } else {
            None
        };
        if let Some(error) = error {
            let _ = reply.send(Err(error.into()));
            return Ok(());
        }
        let current_revision = self.route.view_revision;
        let id = self
            .link
            .send(Body::ReadTerminalHistory(ReadTerminalHistory {
                expected_view_revision: Some(current_revision),
                shell_only,
            }))
            .await?;
        self.history = Some(HistoryRequest {
            id,
            revision: current_revision,
            deadline: Instant::now() + COMMAND_TIMEOUT,
            reply,
        });
        Ok(())
    }

    async fn focus_from_plugin(&mut self, request: FocusRequest) -> Result<()> {
        if request.result.is_closed() {
            return Ok(());
        }
        let run = request.run;
        let session = self.link.session();
        if run.host_id != session.host_id || run.remote_epoch != session.server_epoch {
            request.result.finish();
            return Ok(());
        }
        let state = self.shared.snapshot();
        let reservation = if state.ui.changing || self.pending.is_some() {
            None
        } else {
            self.shared.reserve_view_change()
        };
        let Some(reservation) = reservation else {
            request.result.finish();
            return Ok(());
        };
        let selection = state
            .ui
            .inventory
            .as_ref()
            .filter(|_| state.ui.inventory_ready)
            .and_then(|inventory| {
                inventory
                    .terminals
                    .iter()
                    .find(|terminal| terminal.terminal_id == run.terminal_id)
            })
            .and_then(|terminal| terminal.location.clone());
        let Some(selection) = selection else {
            request.result.finish();
            return Ok(());
        };
        self.view_change = Some(reservation);
        self.shared.ui_changed.send_replace(());
        self.plugin_focus_result = Some(request.result);
        self.select(selection, false, Some(run.terminal_id)).await
    }

    fn finish_plugin_focus(&mut self, ok: bool) {
        let Some(reply) = self.plugin_focus_result.take() else {
            return;
        };
        if !ok {
            reply.finish();
            return;
        }
        let activation = PluginFocusActivation {
            view_epoch: self.shared.snapshot().view_epoch,
            revision: self.route.view_revision,
            reply,
        };
        if let Err(error) = self.activation.try_send(activation) {
            error.into_inner().reply.finish();
        }
    }

    async fn select(
        &mut self,
        selection: ViewSelection,
        open: bool,
        terminal_id: Option<String>,
    ) -> Result<()> {
        if let Some(terminal_id) = terminal_id {
            return self
                .request(
                    Body::FocusViewTerminal(FocusViewTerminal {
                        expected_view_revision: Some(self.route.view_revision),
                        terminal_id,
                        expected_location: Some(selection),
                    }),
                    Operation::View,
                )
                .await;
        }
        if open {
            return self.create(Target::OpenPane(selection), None).await;
        }
        self.request(
            Body::SelectView(SelectView {
                expected_view_revision: Some(self.route.view_revision),
                workspace_id: selection.workspace_id,
                tab_id: selection.tab_id,
                pane_id: selection.pane_id,
            }),
            Operation::View,
        )
        .await
    }

    async fn create(&mut self, target: Target, launch: Option<CreateLaunch>) -> Result<()> {
        let ui = self.shared.snapshot().ui.clone();
        let target = if matches!(target, Target::TabLabel(_)) {
            Target::TabLabel(String::new())
        } else {
            target
        };
        let split_before = launch.as_ref().is_some_and(|spec| spec.split_before);
        let launch = launch
            .filter(|spec| ui.create_view_launch_supported && !spec.argv.is_empty())
            .map(|spec| LaunchCommand {
                argv: spec.argv.into_iter().map(String::into_bytes).collect(),
                ..Default::default()
            });
        self.request(
            Body::CreateView(CreateView {
                expected_view_revision: Some(self.route.view_revision),
                target: Some(target),
                launch,
                plugin_pane: None,
                split_before,
            }),
            Operation::View,
        )
        .await
    }

    async fn create_plugin_pane(
        &mut self,
        target: Target,
        plugin_pane: corvid_protocol::wire::PluginPaneCreate,
        reply: oneshot::Sender<Result<ViewSelection, ProtocolFault>>,
    ) -> Result<()> {
        if !self.shared.snapshot().ui.plugin_panes_supported {
            let _ = reply.send(Err(ProtocolFault::new(
                "UnsupportedCapability",
                "this daemon does not support plugin panes",
            )));
            self.shared
                .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
            return Ok(());
        }
        let target = if matches!(target, Target::TabLabel(_)) {
            Target::TabLabel(String::new())
        } else {
            target
        };
        let id = self
            .link
            .send(Body::CreateView(CreateView {
                expected_view_revision: Some(self.route.view_revision),
                target: Some(target),
                launch: None,
                plugin_pane: Some(plugin_pane),
                split_before: false,
            }))
            .await?;
        self.pending = Some(Pending {
            id,
            deadline: Instant::now() + COMMAND_TIMEOUT,
            kind: Operation::CreatePluginPane(Some(reply)),
        });
        Ok(())
    }

    async fn update_plugin_pane(
        &mut self,
        mut update: corvid_protocol::wire::UpdatePluginPane,
    ) -> Result<()> {
        if !self.shared.snapshot().ui.plugin_panes_supported {
            self.shared
                .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
            return Ok(());
        }
        if update.expected_view_revision.is_none() {
            update.expected_view_revision = Some(self.route.view_revision);
        }
        self.request(Body::UpdatePluginPane(update), Operation::UpdatePluginPane)
            .await
    }

    async fn resize(&mut self, grid: Grid) -> Result<()> {
        let body = Body::ResizeViewport(ResizeViewport {
            client_id: self.route.client_id.clone(),
            connection_generation: self.route.connection_generation,
            viewport: Some(grid.wire()),
        });
        self.request(
            body,
            Operation::Resize {
                requested_cell_size: grid.cell_width_px > 0 && grid.cell_height_px > 0,
            },
        )
        .await
    }

    async fn request(&mut self, body: Body, kind: Operation) -> Result<()> {
        ensure!(
            self.pending.is_none(),
            "another daemon view operation is pending"
        );
        let id = self.link.send(body).await?;
        self.pending = Some(Pending {
            id,
            deadline: Instant::now() + COMMAND_TIMEOUT,
            kind,
        });
        Ok(())
    }

    async fn input(&mut self, bytes: Vec<u8>, paste: bool) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .context("input sequence exhausted")?;
        if paste {
            let id = Uuid::new_v4().to_string();
            self.link
                .send(Body::PasteBegin(PasteBegin {
                    route_token: Some(self.route.clone()),
                    paste_id: id.clone(),
                    input_sequence: self.sequence,
                }))
                .await?;
            for chunk in bytes.chunks(INPUT_CHUNK) {
                self.link
                    .send(Body::PasteChunk(PasteChunk {
                        paste_id: id.clone(),
                        data: chunk.to_vec(),
                    }))
                    .await?;
            }
            self.link
                .send(Body::PasteEnd(PasteEnd { paste_id: id }))
                .await?;
        } else {
            ensure!(bytes.len() <= INPUT_CHUNK, "terminal key input too large");
            self.link
                .send(Body::InputChunk(InputChunk {
                    route_token: Some(self.route.clone()),
                    input_sequence: self.sequence,
                    data: bytes,
                }))
                .await?;
        }
        Ok(())
    }

    async fn receive(&mut self, frame: Frame) -> Result<Option<String>> {
        let frame = match frame {
            Frame::Render(frame) => {
                self.render(frame).await?;
                return Ok(None);
            }
            frame => frame,
        };
        let (id, body) = envelope(&self.link, frame)?;
        if self
            .pending_tab_reorders
            .front()
            .is_some_and(|(expected, _)| id.as_ref() == Some(expected))
        {
            self.receive_tab_reorder_reply(body)?;
            return Ok(None);
        }
        if self
            .history
            .as_ref()
            .is_some_and(|history| id.as_deref() == Some(&history.id))
        {
            self.receive_history_reply(body)?;
            return Ok(None);
        }
        match body {
            Body::ClipboardWrite(clipboard) => self.receive_clipboard(clipboard),
            Body::TerminalNotification(notification) => self.receive_notification(notification),
            Body::TerminalImage(image) => self.shared.ingest_terminal_image(image),
            Body::TerminalDndRequest(request) => self.receive_dnd_request(request),
            Body::ViewRenamed(_) => self.receive_view_renamed(id.as_deref())?,
            Body::PluginPaneUpdated(_) => self.receive_plugin_pane_updated(id.as_deref())?,
            Body::TabPanesRearranged(_) => self.receive_tab_panes_rearranged(id.as_deref())?,
            Body::TabAutoTitleUpdated(_) => self.receive_tab_auto_title_updated(id.as_deref())?,
            Body::ViewChanged(view) => self.receive_view_changed(id.as_deref(), view).await?,
            Body::Pong(_) => {
                if id.is_some() && id == self.preview_tab_req {
                    self.preview_tab_req = None;
                }
            }
            Body::Error(error) => self.receive_error(id, error),
            Body::TerminalExited(exit)
                if !self.route.terminal_id.is_empty()
                    && exit.terminal_id == self.route.terminal_id =>
            {
                return Ok(Some(self.receive_terminal_exited(exit)));
            }
            Body::WorkspaceClientsDisconnected(reply) => {
                self.receive_clients_disconnected(id.as_deref(), reply)?;
            }
            Body::TerminalRestarted(reply) => {
                self.receive_terminal_restarted(id.as_deref(), reply)
                    .await?;
            }
            Body::Detach(_) => return Ok(Some(self.receive_detach(id.as_deref()))),
            _ => bail!("unexpected interactive daemon reply"),
        }
        Ok(None)
    }

    fn receive_tab_reorder_reply(&mut self, body: Body) -> Result<()> {
        self.pending_tab_reorders.pop_front();
        match body {
            Body::TabReordered(_) => Ok(()),
            Body::Error(error) => {
                let message =
                    crate::error_format::format_protocol_fault(&ProtocolFault::from_wire(&error));
                self.shared.update_ui(move |ui| ui.message = message);
                Ok(())
            }
            _ => bail!("unexpected tab reorder reply"),
        }
    }

    fn receive_history_reply(&mut self, body: Body) -> Result<()> {
        let pending = self.history.take().expect("matching history request");
        // A quick down/up gesture or explicit shortcut can follow an in-flight read.
        self.next_history = Instant::now() + corvid_protocol::TERMINAL_HISTORY_INTERVAL;
        let result = match body {
            Body::TerminalHistory(history) if self.is_compatible_revision(pending.revision) => {
                validate_history(&history)?;
                Ok(history)
            }
            Body::TerminalHistory(_) => {
                Err("The terminal view changed. Open history again.".into())
            }
            Body::Error(error) => Err(crate::error_format::format_protocol_fault(
                &ProtocolFault::from_wire(&error),
            )),
            _ => bail!("unexpected terminal history reply"),
        };
        let _ = pending.reply.send(result);
        Ok(())
    }

    fn receive_clipboard(&mut self, clipboard: corvid_protocol::wire::ClipboardWrite) {
        if clipboard.route_token.as_ref() == Some(&self.route) && self.pending.is_none() {
            self.flush_deferred_view_publish();
            self.shared.publish_clipboard(clipboard.text);
        }
    }

    fn receive_notification(&mut self, notification: corvid_protocol::wire::TerminalNotification) {
        if notification.route_token.as_ref() == Some(&self.route) && self.pending.is_none() {
            self.flush_deferred_view_publish();
            self.shared.publish_notification(notification);
        }
    }

    fn receive_dnd_request(&mut self, request: corvid_protocol::wire::TerminalDndRequest) {
        if self.pending.is_none() {
            self.flush_deferred_view_publish();
            self.shared.publish_dnd_request(request);
        }
    }

    fn receive_view_renamed(&mut self, id: Option<&str>) -> Result<()> {
        let pending = self.pending.take().context("unexpected rename result")?;
        ensure!(
            id == Some(&pending.id) && matches!(pending.kind, Operation::Rename),
            "rename result targets another request"
        );
        self.shared
            .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
        Ok(())
    }

    fn receive_plugin_pane_updated(&mut self, id: Option<&str>) -> Result<()> {
        let pending = self
            .pending
            .take()
            .context("unexpected plugin pane update result")?;
        ensure!(
            id == Some(&pending.id) && matches!(pending.kind, Operation::UpdatePluginPane),
            "plugin pane update result targets another request"
        );
        self.shared
            .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
        Ok(())
    }

    fn receive_tab_panes_rearranged(&mut self, id: Option<&str>) -> Result<()> {
        let pending = self
            .pending
            .take()
            .context("unexpected tab panes rearrange result")?;
        ensure!(
            id == Some(&pending.id) && matches!(pending.kind, Operation::RearrangeTabPanes),
            "tab panes rearrange result targets another request"
        );
        self.shared
            .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
        Ok(())
    }

    fn receive_tab_auto_title_updated(&mut self, id: Option<&str>) -> Result<()> {
        let pending = self
            .pending
            .take()
            .context("unexpected tab auto title result")?;
        ensure!(
            id == Some(&pending.id) && matches!(pending.kind, Operation::SetTabAutoTitle),
            "tab auto title result targets another request"
        );
        self.shared
            .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
        Ok(())
    }

    async fn receive_view_changed(
        &mut self,
        id: Option<&str>,
        view: corvid_protocol::wire::ViewChanged,
    ) -> Result<()> {
        let route = view.route_token.context("view update has no route")?;
        let selection = view.selection.context("view update has no selection")?;
        validate_selection(&selection)?;
        ensure!(
            view.view_revision == route.view_revision
                && valid_route(&route)
                && route.writer_lease_generation > 0
                && self.route.client_id == route.client_id
                && self.route.connection_generation == route.connection_generation
                && (route == self.route
                    || self.route.view_revision.checked_add(1) == Some(route.view_revision)),
            "invalid daemon view update"
        );
        let switched_pane =
            selection != self.selected || route.terminal_id != self.route.terminal_id;
        let matches_pending_resize = |pending: &Pending| {
            id == Some(&pending.id)
                || (!switched_pane
                    && id.is_none()
                    && matches!(pending.kind, Operation::Resize { .. }))
        };
        let pending_kind = self
            .pending
            .as_ref()
            .filter(|pending| matches_pending_resize(pending))
            .map(|pending| matches!(pending.kind, Operation::Resize { .. }));
        let pending_resize_cell_size = self.pending.as_ref().and_then(|pending| {
            matches_pending_resize(pending)
                .then_some(match pending.kind {
                    Operation::Resize {
                        requested_cell_size,
                    } => Some(requested_cell_size),
                    _ => None,
                })
                .flatten()
        });
        let matched_pending = if pending_kind.is_some() {
            self.pending.take()
        } else {
            None
        };
        if route != self.route {
            self.apply_new_route(
                route,
                selection,
                view.viewport.context("view update has no viewport")?,
                switched_pane,
                matched_pending,
                pending_resize_cell_size,
            )
            .await?;
        } else if matched_pending.is_some() {
            self.finish_same_route_pending(pending_kind == Some(true))
                .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_new_route(
        &mut self,
        route: RouteToken,
        selection: ViewSelection,
        viewport: corvid_protocol::wire::Viewport,
        switched_pane: bool,
        mut matched_pending: Option<Pending>,
        pending_resize_cell_size: Option<bool>,
    ) -> Result<()> {
        let grid = Grid::read(viewport)?;
        if pending_resize_cell_size == Some(true) && grid.cell_width_px == 0 {
            self.cell_size_supported = false;
        }
        self.grid = grid;
        self.parser = Decoder::new(grid.rows, grid.cols);
        self.route = route;
        self.selected = selection;
        self.applied = None;
        let create_reply = match matched_pending.as_mut().map(|pending| &mut pending.kind) {
            Some(Operation::CreatePluginPane(reply)) => reply.take(),
            _ => None,
        };
        let pending = matched_pending.is_some();
        let was_resize = matched_pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, Operation::Resize { .. }));
        let finish_plugin_focus = pending
            || self
                .deferred_view_publish
                .take()
                .is_some_and(|deferred| deferred.finish_plugin_focus);
        if switched_pane {
            self.resize_base_revision = self.route.view_revision;
            self.clear_pending_resize_input();
            if self.queued_change.take().is_some() {
                self.shared.clear_pending_select_input();
            }
            if self.route.terminal_id.is_empty() {
                self.publish_view();
                if finish_plugin_focus && !self.has_user_view_change() {
                    self.finish_plugin_focus(true);
                }
            } else {
                self.deferred_view_publish = Some(DeferredViewPublish {
                    deadline: Instant::now() + VIEW_CHANGE_RENDER_WAIT,
                    finish_plugin_focus,
                });
            }
        } else if was_resize {
            self.publish_resize_revision();
            if finish_plugin_focus && !self.has_user_view_change() {
                self.finish_plugin_focus(true);
            }
            self.drain_queued_change().await?;
        } else {
            self.resize_base_revision = self.route.view_revision;
            self.publish_view();
            if finish_plugin_focus && !self.has_user_view_change() {
                self.finish_plugin_focus(true);
            }
        }
        if let Some(reply) = create_reply {
            let _ = reply.send(Ok(self.selected.clone()));
        }
        Ok(())
    }

    async fn finish_same_route_pending(&mut self, was_resize: bool) -> Result<()> {
        if was_resize {
            self.drain_queued_change().await?;
            if self.pending.is_none() {
                self.shared
                    .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
                self.finish_plugin_focus(true);
                self.flush_pending_resize_input().await?;
            }
        } else if let Some(deferred) = &mut self.deferred_view_publish {
            deferred.finish_plugin_focus = true;
        } else {
            self.shared
                .update_ui_releasing(self.view_change.take(), |ui| ui.changing = false);
            self.finish_plugin_focus(true);
            self.flush_pending_select_input().await?;
        }
        Ok(())
    }

    fn receive_error(&mut self, id: Option<String>, error: corvid_protocol::wire::RpcError) {
        if id.is_some() && id == self.preview_tab_req {
            self.preview_tab_req = None;
            return;
        }
        let matched_pending = self
            .pending
            .take_if(|pending| id.as_deref() == Some(&pending.id));
        let matched = matched_pending.is_some();
        let fault = ProtocolFault::from_wire(&error);
        let message = crate::error_format::format_protocol_fault(&fault);
        if let Some(pending) = matched_pending
            && let Operation::CreatePluginPane(Some(reply)) = pending.kind
        {
            let _ = reply.send(Err(fault));
        }
        if matched {
            self.finish_plugin_focus(false);
        }
        if self.deferred_view_publish.is_some() {
            self.flush_deferred_view_publish();
        }
        if matched {
            self.clear_pending_resize_input();
            self.queued_change = None;
            self.shared.clear_pending_select_input();
        }
        let release = matched.then(|| self.view_change.take()).flatten();
        self.shared.update_ui_releasing(release, move |ui| {
            if matched {
                ui.changing = false;
            }
            ui.message = message;
        });
    }

    fn receive_terminal_exited(&mut self, exit: corvid_protocol::wire::TerminalExited) -> String {
        self.shared.update_ui(move |ui| {
            ui.closed_view = true;
            ui.selected = None;
            ui.terminal_id = None;
            ui.inventory = None;
            ui.inventory_ready = false;
        });
        format!("Shell exited ({}).", exit.exit_code)
    }

    fn receive_clients_disconnected(
        &mut self,
        id: Option<&str>,
        reply: corvid_protocol::wire::WorkspaceClientsDisconnected,
    ) -> Result<()> {
        let pending = self
            .pending
            .take()
            .context("unexpected disconnect result")?;
        ensure!(
            id == Some(&pending.id) && matches!(pending.kind, Operation::DisconnectOthers),
            "disconnect result targets another request"
        );
        self.shared
            .update_ui_releasing(self.view_change.take(), move |ui| {
                ui.changing = false;
                ui.message = match reply.client_count {
                    0 => "No other clients in this session.".into(),
                    1 => "Disconnected one other client.".into(),
                    count => format!("Disconnected {count} other clients."),
                };
            });
        Ok(())
    }

    async fn receive_terminal_restarted(
        &mut self,
        id: Option<&str>,
        reply: corvid_protocol::wire::TerminalRestarted,
    ) -> Result<()> {
        let pending = self
            .pending
            .take()
            .context("unexpected terminal restart result")?;
        let Operation::RestartTerminal(location) = pending.kind else {
            bail!("terminal restart result targets another request");
        };
        ensure!(
            id == Some(&pending.id),
            "terminal restart result targets another request"
        );
        let is_active = location == self.selected;
        let pane_id = location.pane_id.clone();
        if self
            .deferred_view_publish
            .take()
            .is_some_and(|deferred| deferred.finish_plugin_focus)
        {
            self.finish_plugin_focus(false);
        }
        self.shared.evict_panes(std::slice::from_ref(&pane_id));
        let terminal_id = reply.terminal_id;
        if is_active {
            if let Some(route) = reply.route_token
                && route.terminal_id == terminal_id
            {
                self.route = route;
                self.resize_base_revision = self.route.view_revision;
            }
            self.applied = None;
            self.parser = Decoder::new(self.grid.rows, self.grid.cols);
        }
        let active_revision = self.route.view_revision;
        self.shared
            .publish_view_releasing(self.view_change.take(), move |state| {
                let ui = Arc::make_mut(&mut state.ui);
                ui.changing = false;
                if is_active {
                    ui.terminal_id = Some(terminal_id);
                    state.revision = active_revision;
                }
                ui.message.clear();
                Arc::make_mut(&mut state.pane_images).remove(&pane_id);
            });
        if is_active {
            let _ = self
                .link
                .send(Body::RedrawView(corvid_protocol::wire::RedrawView {
                    view_revision: Some(self.route.view_revision),
                }))
                .await;
        }
        Ok(())
    }

    fn receive_detach(&mut self, id: Option<&str>) -> String {
        if self.pending.as_ref().is_some_and(|pending| {
            id == Some(&pending.id) && matches!(pending.kind, Operation::Close)
        }) {
            self.shared.update_ui(|ui| {
                ui.closed_view = true;
                ui.inventory = None;
                ui.inventory_ready = false;
                ui.selected = None;
            });
            "View closed.".into()
        } else {
            "Detached from Corvid.".into()
        }
    }

    async fn render(&mut self, frame: RenderFrame) -> Result<()> {
        let header = frame.header;
        ensure!(
            header.host_id == self.link.session().host_id
                && header.server_epoch == self.link.session().server_epoch
                && header.client_id == self.route.client_id,
            "daemon render targets another view"
        );
        if let Some(preview) = header.preview {
            if header.view_revision < self.route.view_revision {
                return Ok(());
            }
            ensure!(
                header.view_revision == self.route.view_revision,
                "daemon render targets another view"
            );
            if let Ok(grid) = Grid::read(preview.viewport.context("pane preview has no size")?) {
                let mut parser = Decoder::new(grid.rows, grid.cols);
                parser.process(&frame.ansi);
                parser.set_wrapped_rows(&header.wrapped_rows);
                let screen = Arc::new(parser.screen().clone());
                let pane_id = preview.pane_id;
                self.shared.publish_pane_preview(pane_id, screen);
            }
            return Ok(());
        }
        ensure!(
            header.view_revision == self.route.view_revision,
            "daemon render targets another view"
        );
        match (self.applied, header.base_frame_id) {
            (None, None) => {}
            (Some((generation, previous)), Some(base)) => {
                ensure!(
                    generation == header.render_generation && previous == base,
                    "daemon render base mismatch"
                );
            }
            (Some((generation, previous)), None) => {
                ensure!(
                    header.render_generation > generation && header.frame_id > previous,
                    "stale daemon redraw"
                );
            }
            _ => bail!("daemon must start with a full render"),
        }
        let pointer_shape = header.pointer_shape.map(|_| header.pointer_shape());
        let kitty_keyboard_flags = header.kitty_keyboard_flags.unwrap_or(0);
        let focus_events = header.focus_events.unwrap_or(false);
        let sgr_pixels_mouse = header.sgr_pixels_mouse.unwrap_or(false);
        let meta = corvid_protocol::TerminalFrameMeta {
            wheel_encoding: header.wheel_encoding(),
            mouse_tracking: header.mouse_tracking.map(|_| header.mouse_tracking()),
            alternate_screen: header.alternate_screen,
            terminal_colors: header.terminal_colors,
            pointer_shape,
            kitty_keyboard_flags,
            focus_events,
            sgr_pixels_mouse,
            image_placements: header.image_placements,
            dnd_accept_mimes: header.dnd_accept_mimes,
            tui_overlay_active: header.tui_overlay_active.unwrap_or(false),
        };
        if let Some(deferred) = self.deferred_view_publish.take() {
            self.parser.process(&frame.ansi);
            self.parser.set_wrapped_rows(&header.wrapped_rows);
            let screen = Arc::new(self.parser.screen().clone());
            self.publish_view_with_screen(screen, meta);
            if deferred.finish_plugin_focus {
                self.finish_plugin_focus(true);
            }
        } else {
            self.shared.apply_ansi_with_wrapped_rows(
                self.selected.pane_id.clone(),
                &mut self.parser,
                &frame.ansi,
                &header.wrapped_rows,
                meta,
            );
        }
        self.applied = Some((header.render_generation, header.frame_id));
        self.link
            .send(Body::FrameApplied(FrameApplied {
                render_generation: header.render_generation,
                frame_id: header.frame_id,
            }))
            .await?;
        self.flush_pending_select_input().await?;
        self.flush_pending_resize_input().await?;
        Ok(())
    }
}

fn restamp_change_revision(
    action: &mut Action,
    resize_base_revision: u64,
    current_revision: u64,
) -> bool {
    match action {
        Action::Close(target) => restamp_expected_revision(
            &mut target.expected_view_revision,
            resize_base_revision,
            current_revision,
        ),
        Action::Rename(target) => restamp_expected_revision(
            &mut target.expected_view_revision,
            resize_base_revision,
            current_revision,
        ),
        Action::DisconnectOthers(revision) => {
            if !(resize_base_revision..=current_revision).contains(revision) {
                return false;
            }
            *revision = current_revision;
            true
        }
        Action::Select(..)
        | Action::Create(..)
        | Action::CreatePluginPane { .. }
        | Action::RestartTerminal(_) => true,
        Action::UpdatePluginPane(update) => restamp_expected_revision(
            &mut update.expected_view_revision,
            resize_base_revision,
            current_revision,
        ),
        Action::RearrangeTabPanes(cmd) => restamp_expected_revision(
            &mut cmd.expected_view_revision,
            resize_base_revision,
            current_revision,
        ),
        Action::SetTabAutoTitle(cmd) => restamp_expected_revision(
            &mut cmd.expected_view_revision,
            resize_base_revision,
            current_revision,
        ),
        _ => false,
    }
}

fn restamp_expected_revision(
    expected: &mut Option<u64>,
    resize_base_revision: u64,
    current_revision: u64,
) -> bool {
    match expected {
        Some(rev) if (resize_base_revision..=current_revision).contains(rev) => {
            *rev = current_revision;
            true
        }
        Some(_) => false,
        None => true,
    }
}

fn earliest_tick_deadline(
    history: Option<Instant>,
    reorder: Option<Instant>,
    queued_history: Option<Instant>,
    pending: Option<Instant>,
) -> Option<Instant> {
    [history, reorder, queued_history, pending]
        .into_iter()
        .flatten()
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::{CloseView, RenameView};

    #[test]
    fn earliest_tick_deadline_returns_none_when_idle_and_earliest_when_pending() {
        assert_eq!(earliest_tick_deadline(None, None, None, None), None);

        let base = Instant::now();
        let t1 = base + Duration::from_millis(50);
        let t2 = base + Duration::from_millis(120);
        let t3 = base + Duration::from_millis(300);
        let t4 = base + Duration::from_millis(500);
        assert_eq!(earliest_tick_deadline(Some(t3), None, None, None), Some(t3));
        assert_eq!(
            earliest_tick_deadline(Some(t3), Some(t2), Some(t4), Some(t1)),
            Some(t1)
        );
        assert_eq!(
            earliest_tick_deadline(Some(t3), Some(t1), Some(t2), None),
            Some(t1)
        );
        assert_eq!(
            earliest_tick_deadline(None, None, Some(t2), Some(t4)),
            Some(t2)
        );
    }

    #[test]
    fn restamp_change_updates_compatible_revisions_and_rejects_stale_ones() {
        let mut close = Action::Close(CloseView {
            expected_view_revision: Some(5),
            ..Default::default()
        });
        assert!(restamp_change_revision(&mut close, 5, 6));
        match close {
            Action::Close(target) => assert_eq!(target.expected_view_revision, Some(6)),
            _ => panic!("expected Close"),
        }

        let mut multi_resize_close = Action::Close(CloseView {
            expected_view_revision: Some(5),
            ..Default::default()
        });
        assert!(restamp_change_revision(&mut multi_resize_close, 5, 8));
        match multi_resize_close {
            Action::Close(target) => assert_eq!(target.expected_view_revision, Some(8)),
            _ => panic!("expected Close"),
        }

        let mut rename = Action::Rename(RenameView {
            expected_view_revision: Some(6),
            name: "Renamed".into(),
        });
        assert!(restamp_change_revision(&mut rename, 5, 8));
        match rename {
            Action::Rename(target) => assert_eq!(target.expected_view_revision, Some(8)),
            _ => panic!("expected Rename"),
        }

        let mut disconnect = Action::DisconnectOthers(5);
        assert!(restamp_change_revision(&mut disconnect, 5, 8));
        assert!(matches!(disconnect, Action::DisconnectOthers(8)));

        let mut select = Action::Select(ViewSelection::default(), false);
        assert!(restamp_change_revision(&mut select, 5, 8));

        let mut stale_close = Action::Close(CloseView {
            expected_view_revision: Some(4),
            ..Default::default()
        });
        assert!(!restamp_change_revision(&mut stale_close, 5, 8));

        let mut future_close = Action::Close(CloseView {
            expected_view_revision: Some(9),
            ..Default::default()
        });
        assert!(!restamp_change_revision(&mut future_close, 5, 8));
    }
}
