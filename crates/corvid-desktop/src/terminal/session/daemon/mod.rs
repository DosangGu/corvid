use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::{Instant, timeout};
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::view_state::{Recorder, Target as SavedTarget, ViewStore};
use corvid_client::{ControlEndpoint, InteractiveConnection, RemoteHost, SshRetry};
use corvid_extension_host::{ExtensionHostSettings, FocusRequest, PluginSurfaceJob};
use corvid_presentation::desktop_focus::{FocusFailure, FocusReply};
use corvid_protocol::ansi_screen::Decoder;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ClaimWorkspaceWriter, CloseView, CreateView, DisconnectWorkspaceClients, FocusViewAgent,
    FrameApplied, InputChunk, PasteBegin, PasteChunk, PasteEnd, ReadTerminalHistory,
    ResizeViewport, RouteToken, SelectView, SetPreviewTab, ViewSelection,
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
    AttachTarget, DeckActivation, Destination, Grid, HistoryReply, validate_history,
};
use super::parked::ParkedConnections;
use super::state::{Action, HistoryRead, Shared, ViewChange, publish_attached_view};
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

pub(super) struct DaemonDriver {
    destination: Destination,
    state_dir: PathBuf,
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
        state_dir: PathBuf,
        target: AttachTarget,
        explicit: bool,
        requests: Requests,
        close: oneshot::Sender<bool>,
    ) -> Self {
        let ssh = matches!(destination, Destination::Ssh(_));
        let restoring = matches!(target, AttachTarget::Restore(_));
        Self {
            destination,
            state_dir,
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
        let mut plugin_surfaces = PluginSurfaceJob::default();
        let result = {
            let client = run_reconnecting(
                self.destination.clone(),
                self.state_dir.clone(),
                self.target.clone(),
                self.explicit,
                requests,
                &sink.0,
                &mut plugin_surfaces,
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
        };
        plugin_surfaces.close().await;
        result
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
            Err(error) if ssh_offline => error
                .downcast_ref::<ProtocolFault>()
                .map_or_else(|| format!("{error:#}"), |fault| fault.message.clone()),
            Err(error) => format!("{error:#}"),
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
    pub(super) monitor: ExtensionHostSettings,
    pub(super) recorder: Option<Recorder>,
    pub(super) view_store: ViewStore,
    pub(super) actions: mpsc::Receiver<Action>,
    pub(super) sizes: watch::Receiver<(u64, u64, Grid)>,
    pub(super) activation: mpsc::Sender<DeckActivation>,
    pub(super) prompts: Prompts,
    pub(super) host: Option<String>,
    pub(super) terminal: Option<String>,
    pub(super) writer_resume_token: Option<Uuid>,
    pub(super) closing: oneshot::Receiver<bool>,
    pub(super) parked: ParkedConnections,
    pub(super) attached: Option<oneshot::Sender<()>>,
    pub(super) wake_monitor: bool,
}

struct Client<'a> {
    recorder: Option<&'a Recorder>,
    record_navigation: bool,
    saved_target: SavedTarget,
    link: InteractiveConnection,
    endpoint: ControlEndpoint,
    plugin_surfaces: &'a mut PluginSurfaceJob,
    deck_requests: mpsc::Sender<FocusRequest>,
    deck_result: Option<FocusReply>,
    shared: &'a Shared,
    selected: ViewSelection,
    route: RouteToken,
    grid: Grid,
    cell_size_supported: bool,
    parser: Decoder,
    applied: Option<(u64, u64)>,
    sequence: u64,
    pending: Option<Pending>,
    pending_tab_reorders: VecDeque<(String, Instant)>,
    view_change: Option<ViewChange>,
    activation: mpsc::Sender<DeckActivation>,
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

enum Operation {
    Rename,
    Claim(ViewSelection, bool, Option<String>),
    ClaimClose(CloseView),
    View,
    Close,
    RestartTerminal(ViewSelection),
    Resize { requested_cell_size: bool },
    DisconnectOthers,
}

pub(super) async fn run(
    destination: Destination,
    state_dir: PathBuf,
    target: AttachTarget,
    explicit: bool,
    Requests {
        monitor,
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
        wake_monitor,
    }: &mut Requests,
    shared: &Arc<Shared>,
    plugin_surfaces: &mut PluginSurfaceJob,
) -> Result<String> {
    let AttachedSession {
        endpoint,
        link,
        host,
        epoch,
        selected,
        route,
        grid,
        reconnect_attempt,
        record_navigation,
    } = match attach_session(
        &destination,
        &state_dir,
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
    )
    .await?
    {
        AttachOutcome::Attached(session) => *session,
        AttachOutcome::Finished(message) => return Ok(message),
    };
    let monitor_host = Uuid::parse_str(&host)?;
    let wake_monitor = std::mem::take(wake_monitor) || reconnect_attempt;
    let mut monitor_reconnect = shared.ssh_control_reconnect.subscribe();
    let (focus_scope, mut focus_controller) = mpsc::channel(1);
    let mut monitor_tasks = corvid_async::task::JoinSet::new();
    monitor_tasks.spawn(refresh_agent_monitor(
        monitor.clone(),
        endpoint.clone(),
        monitor_host,
        wake_monitor,
        focus_scope.clone(),
    ));
    let (deck_requests, mut deck_focus) = mpsc::channel(1);
    let focus_epoch = Uuid::parse_str(&epoch)?;
    let focus_requests = deck_requests.clone();
    let mut focus_service = corvid_async::task::JoinSet::new();
    focus_service.spawn(async move {
        if let Some(controller) = focus_controller.recv().await {
            drop(focus_controller);
            // Another window may already own the host's private listener.
            // If it closes, a remaining attached window can take over.
            while !focus_requests.is_closed() {
                let _ = corvid_presentation::desktop_focus::serve(
                    monitor_host,
                    controller,
                    focus_epoch,
                    focus_requests.clone(),
                )
                .await;
                corvid_async::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
    let mut client = Client {
        recorder: recorder.as_ref(),
        record_navigation,
        saved_target: destination.saved_target(),
        link,
        endpoint: endpoint.clone(),
        plugin_surfaces,
        deck_requests,
        deck_result: None,
        shared,
        selected,
        route,
        grid,
        cell_size_supported: true,
        parser: Decoder::new(grid.rows, grid.cols),
        applied: None,
        sequence: 0,
        pending: None,
        pending_tab_reorders: VecDeque::new(),
        view_change: None,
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
    let mut tick = corvid_async::time::interval(Duration::from_millis(100));
    let keep_connection = loop {
        corvid_async::select! {
            close = &mut *closing => break close.unwrap_or(false),
            Ok(()) = monitor_reconnect.changed() if monitor_tasks.is_empty() => {
                monitor_tasks.spawn(refresh_agent_monitor(
                    monitor.clone(),
                    endpoint.clone(),
                    monitor_host,
                    true,
                    focus_scope.clone(),
                ));
            }
            Some(result) = monitor_tasks.join_next() if !monitor_tasks.is_empty() => {
                if let Err(error) = result.unwrap_or_else(|error| Err(error.into())) {
                    shared.update_ui(move |ui| ui.message = format!("Agent monitor unavailable: {error:#}"));
                }
            }
            frame = client.link.receive() => {
                if let Some(message) = client.receive(frame?).await? {
                    return Ok(message);
                }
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
                            let detail = format!("{error:#}");
                            shared.update_ui(move |ui| ui.message = detail);
                        }
                    }
                }
                Some(action) => client.action(action).await?,
                None => break false,
            },
            Ok(()) = preview_tabs.changed() => {
                let tab_id = preview_tabs.borrow_and_update().clone();
                client.set_preview_tab(tab_id).await?;
            }
            Some(request) = deck_focus.recv() => client.focus_from_deck(request).await?,
            result = client.plugin_surfaces.join_next() if !client.plugin_surfaces.is_empty() => {
                if let Some(Err(error)) = result {
                    shared.update_ui(move |ui| ui.message = format!("{error:#}"));
                }
            }
            _ = tick.tick() => {
                let size = *sizes.borrow();
                client.tick(size).await?;
            }
            _ = &mut inventory.finished => bail!("workspace synchronization stopped"),
        }
        if client.pending.is_none() {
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
    match timeout(DETACH_TIMEOUT, client.detach(keep_connection)).await {
        Ok(Ok(true)) => parked.insert(destination, endpoint, client.link).await,
        Ok(Ok(false)) => {}
        Ok(Err(error)) => eprintln!("Desktop detach was not acknowledged: {error:#}"),
        Err(_) => eprintln!("Timed out waiting for Desktop detach"),
    }
    Ok("Detached from Corvid.".into())
}

async fn refresh_agent_monitor(
    settings: ExtensionHostSettings,
    endpoint: ControlEndpoint,
    host: Uuid,
    reconnect: bool,
    focus_scope: mpsc::Sender<Uuid>,
) -> Result<()> {
    let scope = settings.scope(&endpoint, host)?;
    scope.configure(&endpoint)?;
    let _ = focus_scope.try_send(scope.config.controller_id);
    scope
        .ensure_running(&corvid_tui::monitor_executable()?)
        .await?;
    if reconnect {
        scope.reconnect().await?;
    }
    Ok(())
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

    fn publish_view(&self) {
        self.record_view();
        let selected = self.selected.clone();
        let terminal_id = self.route.terminal_id.clone();
        let changing = self.pending.is_some();
        let revision = self.route.view_revision;
        let cell_size = (self.grid.cell_width_px > 0 && self.grid.cell_height_px > 0)
            .then_some((self.grid.cell_width_px, self.grid.cell_height_px));
        let images = Arc::clone(&self.shared.images);
        self.shared.publish_view(move |state| {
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
        } else if self.matches_view(view_epoch, revision)
            && !self.grid.matches_viewport(grid, self.cell_size_supported)
        {
            self.resize(grid).await?;
        }
        Ok(())
    }

    fn matches_view(&self, view_epoch: u64, revision: u64) -> bool {
        revision == self.route.view_revision && view_epoch == self.shared.snapshot().view_epoch
    }

    async fn action(&mut self, action: Action) -> Result<()> {
        let action = match action {
            Action::Change {
                action,
                view_epoch,
                reservation,
            } => {
                if self.pending.is_some() || view_epoch != self.shared.snapshot().view_epoch {
                    return Ok(());
                }
                self.view_change = Some(reservation);
                *action
            }
            action => action,
        };
        match action {
            Action::Change { .. } => unreachable!("view change already unwrapped"),
            Action::FocusAgent(request) => self.focus_from_deck(request).await?,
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
                command,
            } => {
                if command.expected_view_revision == Some(self.route.view_revision)
                    && self.matches_view(view_epoch, self.route.view_revision)
                    && self.pending_tab_reorders.len() < MAX_PENDING_TAB_REORDERS
                {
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
            Action::OpenPluginSurface {
                plugin_id,
                settings,
            } => {
                let host = self.link.session().host_id.clone();
                if let Err(error) = self.plugin_surfaces.open_or_show(
                    &plugin_id,
                    settings,
                    self.endpoint.clone(),
                    host,
                    self.deck_requests.clone(),
                ) {
                    self.shared
                        .update_ui(move |ui| ui.message = format!("{error:#}"));
                }
            }
            Action::Input {
                view_epoch,
                revision,
                bytes,
                paste,
            } if self.pending.is_none()
                && self.applied.is_some()
                && self.matches_view(view_epoch, revision) =>
            {
                self.input(bytes, paste).await?;
            }
            Action::Input { .. } => {}
            Action::UpdateTerminalColors(colors) => {
                if self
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
            Action::Select(selection, open) => self.begin_select(selection, open, None).await?,
            Action::Create(target, provider, provider_id) => {
                self.create(target, provider, provider_id).await?
            }
            Action::Close(target) if target.workspace_id != self.selected.workspace_id => {
                self.request(
                    Body::ClaimWorkspaceWriter(ClaimWorkspaceWriter {
                        workspace_id: target.workspace_id.clone(),
                    }),
                    Operation::ClaimClose(target),
                )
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
        } else if self.pending.is_some() || !self.matches_view(view_epoch, revision) {
            Some("The terminal view changed. Open history again.")
        } else {
            None
        };
        if let Some(error) = error {
            let _ = reply.send(Err(error.into()));
            return Ok(());
        }
        let id = self
            .link
            .send(Body::ReadTerminalHistory(ReadTerminalHistory {
                expected_view_revision: Some(revision),
                shell_only,
            }))
            .await?;
        self.history = Some(HistoryRequest {
            id,
            revision,
            deadline: Instant::now() + COMMAND_TIMEOUT,
            reply,
        });
        Ok(())
    }

    async fn focus_from_deck(&mut self, request: FocusRequest) -> Result<()> {
        if request.result.is_closed() {
            return Ok(());
        }
        let run = request.run;
        let session = self.link.session();
        if run.host_id != session.host_id || run.remote_epoch != session.server_epoch {
            let _ = request.result.send(Err(
                "The agent belongs to a different daemon session.".into()
            ));
            return Ok(());
        }
        let state = self.shared.snapshot();
        let reservation = if state.ui.changing || self.pending.is_some() {
            None
        } else {
            self.shared.reserve_view_change()
        };
        let Some(reservation) = reservation else {
            let _ = request
                .result
                .send(Err("Desktop is changing views. Try again.".into()));
            return Ok(());
        };
        let selection = state
            .ui
            .inventory
            .as_ref()
            .filter(|_| state.ui.inventory_ready)
            .and_then(|inventory| {
                inventory.agents.iter().find(|agent| {
                    agent.agent_run_id == run.agent_run_id && agent.terminal_available
                })
            })
            .and_then(|agent| agent.location.clone());
        let Some(selection) = selection else {
            let _ = request
                .result
                .send(Err("The agent pane is no longer available.".into()));
            return Ok(());
        };
        self.view_change = Some(reservation);
        self.shared.ui_changed.send_replace(());
        self.deck_result = Some(request.result);
        self.begin_select(selection, false, Some(run.agent_run_id))
            .await
    }

    fn finish_deck_focus(&mut self, result: Result<(), FocusFailure>) {
        let Some(reply) = self.deck_result.take() else {
            return;
        };
        if let Err(error) = result {
            let _ = reply.send(Err(error));
            return;
        }
        let activation = DeckActivation {
            view_epoch: self.shared.snapshot().view_epoch,
            revision: self.route.view_revision,
            reply,
        };
        if let Err(error) = self.activation.try_send(activation) {
            let _ = error
                .into_inner()
                .reply
                .send(Err("Desktop could not receive focus.".into()));
        }
    }

    async fn begin_select(
        &mut self,
        selection: ViewSelection,
        open: bool,
        run: Option<String>,
    ) -> Result<()> {
        if selection.workspace_id != self.selected.workspace_id {
            let body = Body::ClaimWorkspaceWriter(ClaimWorkspaceWriter {
                workspace_id: selection.workspace_id.clone(),
            });
            self.request(body, Operation::Claim(selection, open, run))
                .await
        } else {
            self.select(selection, open, run).await
        }
    }

    fn has_run(&self, run: &str, selection: &ViewSelection) -> bool {
        let buffer = self.shared.snapshot();
        buffer.ui.inventory_ready
            && buffer.ui.inventory.as_ref().is_some_and(|inventory| {
                inventory.agents.iter().any(|agent| {
                    agent.agent_run_id == run
                        && agent.terminal_available
                        && agent.location.as_ref() == Some(selection)
                })
            })
    }

    async fn select(
        &mut self,
        selection: ViewSelection,
        open: bool,
        run: Option<String>,
    ) -> Result<()> {
        if let Some(run) = run {
            return self
                .request(
                    Body::FocusViewAgent(FocusViewAgent {
                        expected_view_revision: Some(self.route.view_revision),
                        agent_run_id: run,
                        expected_location: Some(selection),
                    }),
                    Operation::View,
                )
                .await;
        }
        if open {
            return self.create(Target::OpenPane(selection), None, None).await;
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

    async fn create(
        &mut self,
        target: Target,
        provider: Option<corvid_protocol::wire::AgentProvider>,
        provider_id: Option<String>,
    ) -> Result<()> {
        let target = if matches!(target, Target::TabLabel(_))
            && self.shared.snapshot().ui.naming_supported
        {
            Target::TabLabel(String::new())
        } else {
            target
        };
        self.request(
            Body::CreateView(CreateView {
                expected_view_revision: Some(self.route.view_revision),
                target: Some(target),
                agent_provider: provider.map(|provider| provider as i32),
                agent_provider_id: provider_id,
            }),
            Operation::View,
        )
        .await
    }

    async fn resize(&mut self, grid: Grid) -> Result<()> {
        let body = Body::ResizeViewport(ResizeViewport {
            client_id: self.route.client_id.clone(),
            connection_generation: self.route.connection_generation,
            viewport: Some(grid.wire()),
        });
        let Some(reservation) = self.shared.reserve_view_change() else {
            return Ok(());
        };
        self.view_change = Some(reservation);
        self.shared.ui_changed.send_replace(());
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
            self.pending_tab_reorders.pop_front();
            match body {
                Body::TabReordered(_) => {}
                Body::Error(error) => {
                    self.shared.update_ui(move |ui| {
                        ui.message = ProtocolFault::from_wire(&error).to_string()
                    });
                }
                _ => bail!("unexpected tab reorder reply"),
            }
            return Ok(None);
        }
        if self
            .history
            .as_ref()
            .is_some_and(|history| id.as_deref() == Some(&history.id))
        {
            let pending = self.history.take().expect("matching history request");
            // A quick down/up gesture or explicit shortcut can follow an in-flight read.
            self.next_history = Instant::now() + corvid_protocol::TERMINAL_HISTORY_INTERVAL;
            let result = match body {
                Body::TerminalHistory(history) if pending.revision == self.route.view_revision => {
                    validate_history(&history)?;
                    Ok(history)
                }
                Body::TerminalHistory(_) => {
                    Err("The terminal view changed. Open history again.".into())
                }
                Body::Error(error) => Err(ProtocolFault::from_wire(&error).to_string()),
                _ => bail!("unexpected terminal history reply"),
            };
            let _ = pending.reply.send(result);
            return Ok(None);
        }
        match body {
            Body::ClipboardWrite(clipboard) => {
                if clipboard.route_token.as_ref() == Some(&self.route) && self.pending.is_none() {
                    self.shared.publish_clipboard(clipboard.text);
                }
            }
            Body::TerminalNotification(notification) => {
                if notification.route_token.as_ref() == Some(&self.route) && self.pending.is_none()
                {
                    self.shared.publish_notification(notification);
                }
            }
            Body::TerminalImage(image) => {
                self.shared.ingest_terminal_image(image);
            }
            Body::TerminalDndRequest(request) => {
                if self.pending.is_none() {
                    self.shared.publish_dnd_request(request);
                }
            }
            Body::ViewRenamed(_) => {
                let pending = self.pending.take().context("unexpected rename result")?;
                ensure!(
                    id.as_deref() == Some(&pending.id) && matches!(pending.kind, Operation::Rename),
                    "rename result targets another request"
                );
                self.shared.update_ui(|ui| ui.changing = false);
            }
            Body::ViewChanged(view) => {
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
                            || self.route.view_revision.checked_add(1)
                                == Some(route.view_revision)),
                    "invalid daemon view update"
                );
                let pending_resize_cell_size = self.pending.as_ref().and_then(|pending| {
                    (id.as_deref() == Some(&pending.id)
                        || (id.is_none() && matches!(pending.kind, Operation::Resize { .. })))
                    .then_some(match pending.kind {
                        Operation::Resize {
                            requested_cell_size,
                        } => Some(requested_cell_size),
                        _ => None,
                    })
                    .flatten()
                });
                let pending = self.pending.as_ref().is_some_and(|pending| {
                    id.as_deref() == Some(&pending.id)
                        || (id.is_none() && matches!(pending.kind, Operation::Resize { .. }))
                });
                if pending {
                    self.pending = None;
                }
                if route != self.route {
                    let grid = Grid::read(view.viewport.context("view update has no viewport")?)?;
                    if pending_resize_cell_size == Some(true) && grid.cell_width_px == 0 {
                        self.cell_size_supported = false;
                    }
                    self.grid = grid;
                    self.parser = Decoder::new(grid.rows, grid.cols);
                    self.route = route;
                    self.selected = selection;
                    self.applied = None;
                    self.publish_view();
                } else if pending {
                    self.shared.update_ui(|ui| ui.changing = false);
                }
                if pending {
                    self.finish_deck_focus(Ok(()));
                }
            }
            Body::WriterClaimed(claim) => {
                let pending = self.pending.take().context("unsolicited writer claim")?;
                if let Operation::ClaimClose(target) = pending.kind {
                    ensure!(
                        id.as_deref() == Some(&pending.id)
                            && claim.workspace_id == target.workspace_id
                            && claim.generation > 0,
                        "invalid writer claim"
                    );
                    self.request(Body::CloseView(target), Operation::Close)
                        .await?;
                    return Ok(None);
                }
                let Operation::Claim(selection, open, run) = pending.kind else {
                    bail!("unexpected writer claim");
                };
                ensure!(
                    id.as_deref() == Some(&pending.id)
                        && claim.workspace_id == selection.workspace_id
                        && claim.generation > 0,
                    "invalid writer claim"
                );
                if run.as_ref().is_none_or(|run| self.has_run(run, &selection)) {
                    self.select(selection, open, run).await?;
                } else {
                    self.shared.update_ui(|ui| {
                        ui.changing = false;
                        ui.message = "The selected agent has moved or ended.".into();
                    });
                    self.finish_deck_focus(Err("The selected agent has moved or ended.".into()));
                }
            }
            Body::Pong(_) => {
                if id.is_some() && id == self.preview_tab_req {
                    self.preview_tab_req = None;
                }
            }
            Body::Error(error) => {
                if id.is_some() && id == self.preview_tab_req {
                    self.preview_tab_req = None;
                    return Ok(None);
                }
                let matched = self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| id.as_deref() == Some(&pending.id));
                if matched {
                    self.pending = None;
                }
                let fault = ProtocolFault::from_wire(&error);
                let message = fault.to_string();
                if matched {
                    self.finish_deck_focus(Err(fault.into()));
                }
                self.shared.update_ui(move |ui| {
                    if matched {
                        ui.changing = false;
                    }
                    ui.message = message;
                });
            }
            Body::TerminalExited(exit) if exit.terminal_id == self.route.terminal_id => {
                let terminal_id = exit.terminal_id;
                self.shared.update_ui(move |ui| {
                    if let Some(inventory) = &mut ui.inventory {
                        Arc::make_mut(inventory)
                            .terminals
                            .retain(|terminal| terminal.terminal_id != terminal_id);
                    }
                });
                return Ok(Some(format!("Shell exited ({}).", exit.exit_code)));
            }
            Body::WorkspaceClientsDisconnected(reply) => {
                let pending = self
                    .pending
                    .take()
                    .context("unexpected disconnect result")?;
                ensure!(
                    id.as_deref() == Some(&pending.id)
                        && matches!(pending.kind, Operation::DisconnectOthers),
                    "disconnect result targets another request"
                );
                self.shared.update_ui(move |ui| {
                    ui.changing = false;
                    ui.message = match reply.client_count {
                        0 => "No other clients in this session.".into(),
                        1 => "Disconnected one other client.".into(),
                        count => format!("Disconnected {count} other clients."),
                    };
                });
            }
            Body::TerminalRestarted(reply) => {
                let pending = self
                    .pending
                    .take()
                    .context("unexpected terminal restart result")?;
                let Operation::RestartTerminal(location) = pending.kind else {
                    bail!("terminal restart result targets another request");
                };
                ensure!(
                    id.as_deref() == Some(&pending.id),
                    "terminal restart result targets another request"
                );
                let is_active = location == self.selected;
                let pane_id = location.pane_id.clone();
                self.shared.evict_panes(std::slice::from_ref(&pane_id));
                let terminal_id = reply.terminal_id;
                if is_active {
                    if let Some(route) = reply.route_token
                        && route.terminal_id == terminal_id
                    {
                        self.route = route;
                    }
                    self.applied = None;
                    self.parser = Decoder::new(self.grid.rows, self.grid.cols);
                }
                self.shared.publish_view(move |state| {
                    let ui = Arc::make_mut(&mut state.ui);
                    ui.changing = false;
                    if is_active {
                        ui.terminal_id = Some(terminal_id);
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
            }
            Body::Detach(_) => {
                if self.pending.as_ref().is_some_and(|pending| {
                    id.as_deref() == Some(&pending.id) && matches!(pending.kind, Operation::Close)
                }) {
                    self.shared.update_ui(|ui| {
                        ui.closed_view = true;
                        ui.inventory = None;
                        ui.inventory_ready = false;
                        ui.selected = None;
                    });
                    return Ok(Some("View closed.".into()));
                }
                return Ok(Some("Detached from Corvid.".into()));
            }
            _ => bail!("unexpected interactive daemon reply"),
        }
        Ok(None)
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
        self.shared.apply_ansi(
            self.selected.pane_id.clone(),
            &mut self.parser,
            &frame.ansi,
            corvid_protocol::TerminalFrameMeta {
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
            },
        );
        self.applied = Some((header.render_generation, header.frame_id));
        self.link
            .send(Body::FrameApplied(FrameApplied {
                render_generation: header.render_generation,
                frame_id: header.frame_id,
            }))
            .await?;
        Ok(())
    }
}
