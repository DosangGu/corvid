use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::executor::time::{sleep_until, timeout};
use crate::platform::{self, FrameWriter, Stream, WriteHalf, decode_os_string};
use anyhow::Result;
use corvid_async::{Semaphore, SemaphoreGuard, mpsc, oneshot, watch};
use corvid_core::agent::Provider;
use corvid_core::layout::{Axis, CloseTarget, Location, TabPlacement};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::controller::PAIR_CAPABILITY;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentResponded, Attach, AttachRole, Attached, ClipboardWrite, CloseView, CreateView, Envelope,
    FocusViewAgent, LaunchCommand, MoveTab, PanePreviewFrame, Pong, RenderHeader, ReorderTab,
    RouteToken, SetPreviewTab, SplitAxis, TabMoved, TabReordered, TabStep, TerminalExited,
    ViewChanged, Viewport as WireViewport, WorkspaceClientsDisconnected, WorkspaceRestored,
    WriterClaimed,
};
use corvid_protocol::{
    ADAPTIVE_VIEWPORT_CAPABILITY, CLAIM_WORKSPACE_CAPABILITY, CLIPBOARD_WRITE_CAPABILITY,
    CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY, COMMAND_TIMEOUT, CREATE_VIEW_CAPABILITY,
    DEFAULT_SHELL_CAPABILITY, LEGACY_DEFAULT_LAUNCH_CAPABILITY, MOVE_TAB_CAPABILITY,
    PANE_PREVIEW_CAPABILITY, PeerRole, ProtocolFault, RESPONSE_NOTIFICATION_CAPABILITY,
    RenderFrame, STATUS_BAR_CAPABILITY, Session, TERMINAL_HISTORY_CAPABILITY,
    WRITER_RESUME_CAPABILITY,
};
use uuid::Uuid;

use crate::control::handshake;
use crate::identity::Identity;
use crate::incoming::Incoming;
use crate::projection::selection;
use crate::terminal::{Action, Event, Keymap, Launch, Render, TerminalHandle, TuiViewport};
use crate::workspaces::{
    Active, AttachFailure, AttachTarget, Closed, Destination, FocusDispatch, FocusRecovery,
    Workspaces,
};

const CAPABILITIES: &[&str] = &[
    corvid_protocol::RESTORE_AGENTS_CAPABILITY,
    corvid_protocol::ATTACH_RECOVERY_CAPABILITY,
    corvid_protocol::VIEW_TITLES_CAPABILITY,
    "attach.v1",
    corvid_protocol::PANE_WRITERS_CAPABILITY,
    corvid_protocol::SESSION_CLIENTS_CAPABILITY,
    WRITER_RESUME_CAPABILITY,
    corvid_protocol::GRACEFUL_DETACH_CAPABILITY,
    corvid_protocol::PARK_TERMINAL_CAPABILITY,
    corvid_protocol::ATTACH_AGENT_CAPABILITY,
    corvid_protocol::RESUME_ATTACH_CAPABILITY,
    "render.v1",
    "ping.v1",
    "paste.v1",
    "tabs.v1",
    "select_view.v1",
    CLAIM_WORKSPACE_CAPABILITY,
    CREATE_VIEW_CAPABILITY,
    corvid_protocol::CREATE_VIEW_AGENT_CAPABILITY,
    corvid_protocol::WORKSPACE_DIRECTORY_CAPABILITY,
    CLOSE_VIEW_CAPABILITY,
    PANE_PREVIEW_CAPABILITY,
    corvid_protocol::TAB_PREVIEW_CAPABILITY,
    TERMINAL_HISTORY_CAPABILITY,
    COMMAND_HISTORY_CAPABILITY,
    CLIPBOARD_WRITE_CAPABILITY,
    MOVE_TAB_CAPABILITY,
    corvid_protocol::REORDER_TAB_CAPABILITY,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    PAIR_CAPABILITY,
    STATUS_BAR_CAPABILITY,
    corvid_protocol::WORKSPACE_UI_CAPABILITY,
    ADAPTIVE_VIEWPORT_CAPABILITY,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    RESPONSE_NOTIFICATION_CAPABILITY,
    corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY,
    corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY,
    corvid_protocol::KITTY_GRAPHICS_CAPABILITY,
    corvid_protocol::KITTY_DND_CAPABILITY,
    corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY,
    DEFAULT_SHELL_CAPABILITY,
    LEGACY_DEFAULT_LAUNCH_CAPABILITY,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "agent_launch.v1",
    #[cfg(windows)]
    corvid_protocol::PROCESS_AGENT_LAUNCH_CAPABILITY,
];
const MAX_INPUT_CHUNK: usize = 8192;
// Leave room for new interactive clients even if several Desktop windows park.
static PARKED_TERMINALS: Semaphore = Semaphore::new(crate::MAX_TUI_CONNECTIONS / 2);
type ParkedTerminal = Option<SemaphoreGuard<'static>>;

pub(crate) async fn serve(
    stream: Stream,
    identity: &Identity,
    workspaces: &Workspaces,
) -> Result<()> {
    let Some((session, reader, mut writer)) = timeout(
        COMMAND_TIMEOUT,
        handshake(stream, identity, PeerRole::Tui, CAPABILITIES),
    )
    .await??
    else {
        return Ok(());
    };
    let mut incoming = Incoming::start(reader);
    let mut parked: ParkedTerminal = None;
    loop {
        let Some(request) = read_attach(
            &session,
            &mut incoming,
            &mut writer,
            workspaces,
            parked.is_some(),
        )
        .await?
        else {
            return Ok(());
        };
        parked = serve_attachment(
            &session,
            &mut incoming,
            &mut writer,
            request,
            workspaces,
            parked,
        )
        .await?;
        if parked.is_none() {
            return Ok(());
        }
    }
}

async fn read_attach(
    session: &Session,
    incoming: &mut Incoming,
    writer: &mut FrameWriter<WriteHalf>,
    workspaces: &Workspaces,
    parked: bool,
) -> Result<Option<Envelope>> {
    let mut browsing = false;
    loop {
        let idle = if browsing {
            Duration::from_secs(60)
        } else {
            COMMAND_TIMEOUT
        };
        let request = if parked {
            incoming.requests.recv().await
        } else {
            timeout(idle, incoming.requests.recv()).await?
        };
        let Some(request) = request.transpose()? else {
            return Ok(None);
        };
        if parked && matches!(session.validate_request(&request), Ok(Body::Ping(_))) {
            send(session, writer, request.request_id, Body::Pong(Pong {})).await?;
            continue;
        }
        if let Some(Body::BrowseDirectories(query)) = request.body.as_ref() {
            let result = match session.validate_request(&request) {
                Ok(_) => crate::directories::browse(query.clone()).await,
                Err(error) => Err(error),
            };
            let body = match result {
                Ok(listing) => Body::DirectoryListing(listing),
                Err(error) => Body::Error(error.into_wire()),
            };
            send(session, writer, request.request_id, body).await?;
            browsing = true;
            continue;
        }
        if let Some(Body::RestoreWorkspace(_)) = &request.body {
            let result = match session.validate_request(&request) {
                Ok(Body::RestoreWorkspace(restore)) => {
                    workspaces
                        .restore_workspace(
                            restore,
                            request.request_id.as_deref().expect("validated request ID"),
                        )
                        .await
                }
                Err(fault) => Err(fault),
                Ok(_) => unreachable!(),
            };
            let body = match result {
                Ok(result) => Body::WorkspaceRestored(result),
                Err(error) => Body::Error(error.into_wire()),
            };
            send(session, writer, request.request_id, body).await?;
            continue;
        }
        return Ok(Some(request));
    }
}

async fn serve_attachment(
    session: &Session,
    incoming: &mut Incoming,
    writer: &mut FrameWriter<WriteHalf>,
    request: Envelope,
    workspaces: &Workspaces,
    parked: ParkedTerminal,
) -> Result<ParkedTerminal> {
    let client = Uuid::new_v4();
    let (focus_tx, focuses) = mpsc::channel(1);
    let (disconnect, disconnected) = oneshot::channel();
    let (notice_tx, notices) = mpsc::channel(8);
    let target = match session.validate_request(&request) {
        Ok(Body::Attach(attach)) => {
            let pane_stream_enabled = attach
                .terminal_capabilities
                .iter()
                .any(|capability| capability == PANE_PREVIEW_CAPABILITY);
            attach_target(attach).await.map(|target| {
                let enabled = attach
                    .terminal_capabilities
                    .iter()
                    .any(|capability| capability == RESPONSE_NOTIFICATION_CAPABILITY);
                (target, enabled, pane_stream_enabled)
            })
        }
        Ok(_) => Err(invalid("expected Attach request")),
        Err(error) => Err(error),
    };
    let (active, pane_stream_enabled) = match target {
        Ok((target, enabled, pane_stream_enabled)) => {
            #[cfg(windows)]
            let _ = (enabled, notice_tx);
            let active = workspaces
                .attach(
                    client,
                    target,
                    focus_tx,
                    Some(disconnect),
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    enabled.then_some(notice_tx),
                )
                .await;
            (active, pane_stream_enabled)
        }
        Err(error) => (Err(error.into()), false),
    };
    let active = match active {
        Ok(active) => active,
        Err(error) => {
            let reply = match error {
                AttachFailure::Fault(fault) => Body::Error(fault.into_wire()),
                AttachFailure::Recovery(pane) => {
                    Body::WorkspaceRestored(WorkspaceRestored { panes: vec![*pane] })
                }
            };
            send(session, writer, request.request_id, reply).await?;
            return Ok(parked);
        }
    };
    drop(parked);
    let result = serve_active(
        session,
        incoming,
        writer,
        request.request_id,
        active,
        workspaces,
        ClientEvents {
            focuses,
            notices,
            disconnected,
            pane_stream_enabled,
        },
    )
    .await;
    workspaces.release(client).await;
    result
}

async fn serve_active(
    session: &Session,
    incoming: &mut Incoming,
    writer: &mut FrameWriter<WriteHalf>,
    request_id: Option<String>,
    active: Active,
    workspaces: &Workspaces,
    client_events: ClientEvents,
) -> Result<ParkedTerminal> {
    let route = active.route;
    let attached = Attached {
        client_id: route.client_id.to_string(),
        connection_generation: route.connection_generation,
        route_token: Some(wire_route(route)),
        writer_leases: vec![active.location.workspace.to_string()],
        selection: Some(selection(active.location)),
        writer_resume_token: active.resume_token.map(|token| token.as_bytes().to_vec()),
    };
    send(session, writer, request_id, Body::Attached(attached)).await?;
    let pane_stream_enabled = client_events.pane_stream_enabled;
    TuiConnection {
        session,
        writer,
        active,
        workspaces,
        client_events,
        preview_tab: None,
        pane_stream_enabled,
        pane_stream: PaneStream::default(),
        last_history: None,
        parked: None,
    }
    .run(incoming)
    .await
}

const PANE_PUSH_INTERVAL: Duration = Duration::from_millis(60);

struct WatchedPane {
    handle: TerminalHandle,
    version_rx: watch::Receiver<u64>,
    sent_version: Option<u64>,
    last_sent: Option<Instant>,
}

#[derive(Default)]
struct PaneStream {
    watched: HashMap<Uuid, WatchedPane>,
}

impl PaneStream {
    fn sync(&mut self, handles: Vec<(Uuid, TerminalHandle)>) {
        self.watched
            .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
        for (pane, handle) in handles {
            self.watched.entry(pane).or_insert_with(|| WatchedPane {
                version_rx: handle.screen_version(),
                handle,
                sent_version: None,
                last_sent: None,
            });
        }
    }

    async fn next_ready(&mut self) -> Option<(Uuid, TerminalHandle, u64)> {
        let now = Instant::now();
        let mut earliest_wake: Option<Instant> = None;
        for (&pane, entry) in &self.watched {
            let current = *entry.version_rx.borrow();
            if entry.sent_version == Some(current) {
                continue;
            }
            let ready_at = entry
                .last_sent
                .map_or(now, |last| last + PANE_PUSH_INTERVAL);
            if ready_at <= now {
                return Some((pane, entry.handle.clone(), current));
            }
            earliest_wake = Some(earliest_wake.map_or(ready_at, |best| best.min(ready_at)));
        }
        if let Some(wake) = earliest_wake {
            sleep_until(wake).await;
            return None;
        }
        if self.watched.is_empty() {
            std::future::pending::<()>().await;
            return None;
        }
        let waiters: Vec<_> = self
            .watched
            .values_mut()
            .map(|entry| Box::pin(entry.version_rx.changed()))
            .collect();
        let _ = futures_util::future::select_all(waiters).await;
        None
    }

    fn mark_sent(&mut self, pane: Uuid, version: u64) {
        if let Some(entry) = self.watched.get_mut(&pane) {
            entry.sent_version = Some(version);
            entry.last_sent = Some(Instant::now());
        }
    }
}

struct TuiConnection<'a> {
    session: &'a Session,
    writer: &'a mut FrameWriter<WriteHalf>,
    active: Active,
    workspaces: &'a Workspaces,
    client_events: ClientEvents,
    preview_tab: Option<Uuid>,
    pane_stream_enabled: bool,
    pane_stream: PaneStream,
    last_history: Option<Instant>,
    parked: ParkedTerminal,
}

struct ClientEvents {
    focuses: mpsc::Receiver<FocusDispatch>,
    notices: mpsc::Receiver<Provider>,
    disconnected: oneshot::Receiver<()>,
    pane_stream_enabled: bool,
}

impl TuiConnection<'_> {
    async fn run(mut self, incoming: &mut Incoming) -> Result<ParkedTerminal> {
        self.sync_pane_stream().await;
        loop {
            corvid_async::select! {
                biased;
                _ = &mut self.client_events.disconnected => {
                    self.active.events.close();
                    self.send(None, Body::Detach(corvid_protocol::wire::Detach {})).await?;
                    return Ok(None);
                }
                event = self.active.events.recv() => {
                    let Some(event) = event else { return Ok(None) };
                    if self.event(event).await? { return Ok(None) }
                }
                request = incoming.requests.recv() => {
                    let Some(request) = request else { return Ok(None) };
                    if self.request(request?).await? { return Ok(self.parked) }
                }
                command = self.client_events.focuses.recv() => {
                    let Some(command) = command else { return Ok(None) };
                    if self.focus(command).await? { return Ok(None) }
                }
                Some(provider) = self.client_events.notices.recv() => {
                    self.send(None, Body::AgentResponded(AgentResponded {
                        provider: crate::projection::provider(provider) as i32,
                        provider_id: None,
                    })).await?;
                }
                ready = self.pane_stream.next_ready() => {
                    if let Some((pane_id, handle, version)) = ready {
                        self.push_pane_preview(pane_id, &handle, version).await?;
                    }
                }
            }
        }
    }

    async fn request(&mut self, request: Envelope) -> Result<bool> {
        let client = self.active.route.client_id;
        let body = match self.session.validate_request(&request) {
            Ok(body) => body,
            Err(fault) => {
                self.fault(request.request_id, fault).await?;
                return Ok(false);
            }
        };
        match body {
            Body::Detach(_) => return Ok(true),
            Body::GracefulDetach(detach) => {
                self.active.events.close();
                let body = match self.active.terminal.retire_view(self.active.route).await {
                    Ok(()) => Body::Detach(corvid_protocol::wire::Detach {}),
                    Err(error) => Body::Error(error.into_wire()),
                };
                self.workspaces.release(client).await;
                let body = if detach.keep_connection
                    && self
                        .session
                        .capabilities
                        .iter()
                        .any(|cap| cap == corvid_protocol::PARK_TERMINAL_CAPABILITY)
                    && matches!(body, Body::Detach(_))
                    && let Some(permit) = PARKED_TERMINALS.try_acquire()
                {
                    self.parked = Some(permit);
                    Body::Pong(Pong {})
                } else {
                    body
                };
                self.send(request.request_id, body).await?;
                return Ok(true);
            }
            Body::IssuePairingCode(_) => self.pair(request.request_id).await?,
            Body::SelectView(view) => {
                let destination = exact_destination(view, self.active.route.view_revision);
                match destination {
                    Ok(destination) => self.switch(destination, request.request_id, false).await?,
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::CreateView(view) => {
                match create_destination(view, self.active.route.view_revision).await {
                    Ok(destination) => self.switch(destination, request.request_id, false).await?,
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::RenameView(view) => {
                let result = match require_view(
                    view.expected_view_revision,
                    self.active.route.view_revision,
                ) {
                    Ok(()) if view.pane => Err(invalid("pane titles follow the terminal")),
                    Ok(()) => {
                        self.workspaces
                            .rename_tab(&self.active, view.name.clone())
                            .await
                    }
                    Err(fault) => Err(fault),
                };
                match result {
                    Ok(()) => {
                        self.send(
                            request.request_id,
                            Body::ViewRenamed(corvid_protocol::wire::ViewRenamed {}),
                        )
                        .await?
                    }
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::CloseView(view) => match close_target(view, self.active.route.view_revision) {
                Ok(target) => return self.close(target, request.request_id, false).await,
                Err(fault) => self.fault(request.request_id, fault).await?,
            },
            Body::RestartTerminal(restart) => {
                let result = match require_view(
                    restart.expected_view_revision,
                    self.active.route.view_revision,
                ) {
                    Ok(()) => match restart
                        .location
                        .as_ref()
                        .ok_or_else(|| invalid("missing restart location"))
                        .and_then(parse_selection)
                    {
                        Ok(location) => self
                            .workspaces
                            .restart_terminal(self.active.route.client_id, location)
                            .await
                            .map(|(new_id, new_route)| (location, new_id, new_route)),
                        Err(fault) => Err(fault),
                    },
                    Err(fault) => Err(fault),
                };
                match result {
                    Ok((location, new_id, new_route)) => {
                        if let Some(route) = new_route
                            && self.active.location == location
                        {
                            self.active.route = route;
                        }
                        let route_token = wire_route(new_route.unwrap_or(self.active.route));
                        self.send(
                            request.request_id,
                            Body::TerminalRestarted(corvid_protocol::wire::TerminalRestarted {
                                terminal_id: new_id.to_string(),
                                route_token: Some(route_token),
                            }),
                        )
                        .await?;
                    }
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::FocusViewAgent(agent) => {
                return self
                    .focus_own_agent(agent, request.request_id.clone())
                    .await;
            }
            Body::SetPreviewTab(preview) => {
                self.set_preview_tab(preview, request.request_id.clone())
                    .await?
            }
            Body::ReadTerminalHistory(history) => {
                let result = self.history(history).await;
                match result {
                    Ok(history) => {
                        self.send(request.request_id, Body::TerminalHistory(history))
                            .await?
                    }
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::DisconnectWorkspaceClients(disconnect) => {
                match require_view(
                    disconnect.expected_view_revision,
                    self.active.route.view_revision,
                ) {
                    Ok(()) => self.disconnect_others(request.request_id).await?,
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::ClaimWorkspaceWriter(claim) => {
                let workspace = parse_id(&claim.workspace_id);
                let result = match workspace {
                    Ok(workspace) => {
                        self.workspaces
                            .claim(client, workspace, self.active.viewport.content())
                            .await
                    }
                    Err(fault) => Err(fault),
                };
                match result {
                    Ok(generation) => {
                        let reply = Body::WriterClaimed(WriterClaimed {
                            workspace_id: claim.workspace_id.clone(),
                            generation,
                        });
                        self.send(request.request_id, reply).await?
                    }
                    Err(fault) => self.fault(request.request_id, fault).await?,
                }
            }
            Body::MoveTab(command) => match self.move_tab(command).await {
                Ok(moved) => self.send(request.request_id, Body::TabMoved(moved)).await?,
                Err(fault) => self.fault(request.request_id, fault).await?,
            },
            Body::ReorderTab(command) => match self.reorder_tab(command).await {
                Ok(reordered) => {
                    self.send(request.request_id, Body::TabReordered(reordered))
                        .await?
                }
                Err(fault) => self.fault(request.request_id, fault).await?,
            },
            Body::UpdateTerminalColors(update) => match self.update_terminal_colors(update).await {
                Ok(()) => {}
                Err(fault) => self.fault(request.request_id, fault).await?,
            },
            body => {
                let action = command(client, body).unwrap_or_else(Action::Rejected);
                self.active
                    .terminal
                    .action(client, request.request_id, action)
                    .await?;
            }
        }
        Ok(false)
    }

    async fn move_tab(&self, command: &MoveTab) -> Result<TabMoved, ProtocolFault> {
        require_view(
            command.expected_view_revision,
            self.active.route.view_revision,
        )?;
        let tab = parse_id(&command.tab_id)?;
        let workspace = parse_id(&command.destination_workspace_id)?;
        self.workspaces.move_tab(&self.active, tab, workspace).await
    }

    async fn reorder_tab(&self, command: &ReorderTab) -> Result<TabReordered, ProtocolFault> {
        use corvid_protocol::wire::reorder_tab::Placement;

        let route = self.active.route;
        require_view(command.expected_view_revision, route.view_revision)?;
        let workspace = parse_id(&command.workspace_id)?;
        let tab = parse_id(&command.tab_id)?;
        let placement = match &command.placement {
            Some(Placement::Step(step)) => match TabStep::try_from(*step) {
                Ok(TabStep::Left) => TabPlacement::Left,
                Ok(TabStep::Right) => TabPlacement::Right,
                _ => return Err(invalid("invalid tab step")),
            },
            Some(Placement::BeforeTabId(anchor)) => TabPlacement::Before(parse_id(anchor)?),
            Some(Placement::AfterTabId(anchor)) => TabPlacement::After(parse_id(anchor)?),
            None => return Err(invalid("missing tab placement")),
        };
        let commit_sequence = self
            .workspaces
            .reorder_tab(route, workspace, tab, placement)
            .await?;
        Ok(TabReordered { commit_sequence })
    }

    async fn event(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::RenameTab(route, name) if route == self.active.route => {
                if let Err(fault) = self.workspaces.rename_tab(&self.active, name).await {
                    self.fault(None, fault).await?;
                }
            }
            Event::RenameTab(_, _) => {}
            Event::ClipboardWrite {
                route,
                text,
                user_initiated,
            } if route == self.active.route && corvid_protocol::valid_clipboard_text(&text) => {
                self.send(
                    None,
                    Body::ClipboardWrite(ClipboardWrite {
                        route_token: Some(wire_route(route)),
                        text,
                        user_initiated,
                    }),
                )
                .await?;
            }
            Event::ClipboardWrite { .. } => {}
            Event::TerminalNotification {
                route,
                mut notification,
            } if route == self.active.route => {
                notification.route_token = Some(wire_route(route));
                notification.terminal_id = route.terminal_id.to_string();
                if corvid_protocol::valid_terminal_notification(&notification) {
                    self.send(None, Body::TerminalNotification(notification))
                        .await?;
                }
            }
            Event::TerminalNotification { .. } => {}
            Event::TerminalDndRequest { route, request } if route == self.active.route => {
                self.send(None, Body::TerminalDndRequest(request)).await?;
            }
            Event::TerminalDndRequest { .. } => {}
            Event::TerminalImage { route, image } if route == self.active.route => {
                self.send(None, Body::TerminalImage(image)).await?;
            }
            Event::TerminalImage { .. } => {}
            Event::Render(render) if render.route == self.active.route => {
                self.render(*render).await?
            }
            Event::Render(_) => {}
            Event::ViewChanged {
                route,
                viewport,
                cell_width_px,
                cell_height_px,
            } => {
                self.active.route = route;
                self.active.viewport.outer = viewport;
                self.active.viewport.cell_width_px = cell_width_px;
                self.active.viewport.cell_height_px = cell_height_px;
                self.workspaces.resize_hidden(&self.active).await;
                self.view_changed(None, false).await?;
            }
            Event::Exited {
                terminal_id,
                status,
            } => {
                let exited = TerminalExited {
                    terminal_id: terminal_id.to_string(),
                    exit_code: status.exit_code(),
                    signal: status.signal().map(str::to_owned),
                };
                self.send(None, Body::TerminalExited(exited)).await?;
                return Ok(true);
            }
            Event::Error { request_id, fault } => self.fault(request_id, fault).await?,
            Event::Pong { request_id } => self.send(request_id, Body::Pong(Pong {})).await?,
            Event::Detached => {
                self.send(None, Body::Detach(corvid_protocol::wire::Detach {}))
                    .await?;
                return Ok(true);
            }
            Event::Tab(command) => self.switch(Destination::Tab(command), None, true).await?,
            Event::Click(pane, mouse) => {
                let destination = Location {
                    pane,
                    ..self.active.location
                };
                self.switch(Destination::Exact(destination), None, true)
                    .await?;
                if self.active.location == destination {
                    self.active
                        .terminal
                        .action(
                            self.active.route.client_id,
                            None,
                            Action::MouseClick {
                                route: self.active.route,
                                mouse,
                            },
                        )
                        .await?;
                }
            }
            Event::Close(target) => {
                if self.close(target, None, true).await? {
                    return Ok(true);
                }
            }
            Event::Restart(location) => {
                match self
                    .workspaces
                    .restart_terminal(self.active.route.client_id, location)
                    .await
                {
                    Ok((_, new_route)) => {
                        if let Some(route) = new_route
                            && self.active.location == location
                        {
                            self.active.route = route;
                        }
                    }
                    Err(fault) => self.fault(None, fault).await?,
                }
            }
            Event::PairController => self.pair(None).await?,
            Event::DisconnectOthers => self.disconnect_others(None).await?,
        }
        Ok(false)
    }

    async fn disconnect_others(&mut self, id: Option<String>) -> Result<()> {
        match self.workspaces.disconnect_others(&self.active).await {
            Ok(client_count) => {
                self.send(
                    id,
                    Body::WorkspaceClientsDisconnected(WorkspaceClientsDisconnected {
                        client_count,
                    }),
                )
                .await
            }
            Err(fault) => self.fault(id, fault).await,
        }
    }

    async fn pair(&mut self, id: Option<String>) -> Result<()> {
        let route = self.active.route;
        match self
            .workspaces
            .issue_pairing_code(route.client_id, route.connection_generation)
            .await
        {
            Ok(code) => self.send(id, Body::PairingCode(code)).await,
            Err(fault) => self.fault(id, fault).await,
        }
    }

    async fn focus(&mut self, command: FocusDispatch) -> Result<bool> {
        match self.workspaces.focus(&self.active, &command).await {
            Ok(focused) => {
                let changed = focused.active.is_some();
                if let Some(active) = focused.active {
                    self.active = active;
                }
                command.complete(Ok(focused.reply));
                if changed {
                    self.view_changed(None, false).await?;
                }
            }
            Err(rejected) => {
                command.complete(Err(rejected.fault));
                match rejected.recovery {
                    FocusRecovery::Unchanged => {}
                    FocusRecovery::Restored(route) => {
                        self.active.route = route;
                        self.view_changed(None, false).await?;
                    }
                    FocusRecovery::Lost => return Ok(true),
                }
            }
        }
        Ok(false)
    }

    async fn focus_own_agent(
        &mut self,
        agent: &FocusViewAgent,
        request_id: Option<String>,
    ) -> Result<bool> {
        let target = (|| {
            require_view(
                agent.expected_view_revision,
                self.active.route.view_revision,
            )?;
            let run = parse_id(&agent.agent_run_id)?;
            let view = agent
                .expected_location
                .as_ref()
                .ok_or_else(|| invalid("missing agent location"))?;
            let location = parse_selection(view)?;
            Ok((run, location))
        })();
        let (run, location) = match target {
            Ok(target) => target,
            Err(fault) => {
                self.fault(request_id, fault).await?;
                return Ok(false);
            }
        };
        match self
            .workspaces
            .focus_own_agent(&self.active, run, location)
            .await
        {
            Ok(focused) => {
                if let Some(active) = focused.active {
                    self.active = active;
                }
                self.view_changed(request_id, false).await?;
            }
            Err(rejected) => {
                if let FocusRecovery::Restored(route) = rejected.recovery {
                    self.active.route = route;
                    self.view_changed(None, false).await?;
                }
                self.fault(request_id, rejected.fault).await?;
                return Ok(matches!(rejected.recovery, FocusRecovery::Lost));
            }
        }
        Ok(false)
    }

    async fn switch(
        &mut self,
        destination: Destination,
        request_id: Option<String>,
        modal: bool,
    ) -> Result<()> {
        match self.workspaces.switch(&self.active, destination).await {
            Ok(Some(switched)) => {
                self.active = switched.active;
                self.view_changed(request_id, switched.paste_discarded)
                    .await?;
            }
            Ok(None) => {
                if modal {
                    self.active.terminal.resume(self.active.route).await?;
                }
                if request_id.is_some() {
                    self.view_changed(request_id, false).await?;
                }
            }
            Err(fault) => {
                if modal {
                    self.active.terminal.resume(self.active.route).await?;
                }
                self.fault(request_id, fault).await?;
            }
        }
        Ok(())
    }

    async fn close(
        &mut self,
        target: CloseTarget,
        request_id: Option<String>,
        modal: bool,
    ) -> Result<bool> {
        match self.workspaces.close(&self.active, target).await {
            Ok(Closed::Switched(switched)) => {
                self.active = switched.active;
                self.view_changed(request_id, switched.paste_discarded)
                    .await?;
            }
            Ok(Closed::Unchanged) => {
                if modal {
                    self.active.terminal.resume(self.active.route).await?;
                }
                self.view_changed(request_id, false).await?;
            }
            Ok(Closed::Detached) => {
                self.send(request_id, Body::Detach(corvid_protocol::wire::Detach {}))
                    .await?;
                return Ok(true);
            }
            Err(fault) => {
                if modal {
                    self.active.terminal.resume(self.active.route).await?;
                }
                self.fault(request_id, fault).await?;
            }
        }
        Ok(false)
    }

    async fn view_changed(
        &mut self,
        request_id: Option<String>,
        paste_discarded: bool,
    ) -> Result<()> {
        self.preview_tab = None;
        self.sync_pane_stream().await;
        let viewport = self.active.viewport.outer;
        let view = ViewChanged {
            view_revision: self.active.route.view_revision,
            selection: Some(selection(self.active.location)),
            route_token: Some(wire_route(self.active.route)),
            viewport: Some(WireViewport {
                cols: viewport.cols.get().into(),
                rows: viewport.rows.get().into(),
                cell_width_px: (self.active.viewport.cell_width_px > 0)
                    .then_some(self.active.viewport.cell_width_px),
                cell_height_px: (self.active.viewport.cell_height_px > 0)
                    .then_some(self.active.viewport.cell_height_px),
            }),
            paste_discarded,
        };
        self.send(request_id, Body::ViewChanged(view)).await
    }

    async fn render(&mut self, render: Render) -> Result<()> {
        let header = RenderHeader {
            host_id: self.session.host_id.clone(),
            server_epoch: self.session.server_epoch.clone(),
            client_id: render.route.client_id.to_string(),
            view_revision: render.route.view_revision,
            render_generation: render.generation,
            frame_id: render.frame_id,
            base_frame_id: render.base_frame_id,
            ansi_bytes: render.ansi.len() as u32,
            preview: None,
            wheel_encoding: render.meta.wheel_encoding.into(),
            alternate_screen: render.meta.alternate_screen,
            mouse_tracking: render.meta.mouse_tracking.map(Into::into),
            terminal_colors: render.meta.terminal_colors,
            pointer_shape: render.meta.pointer_shape.map(Into::into),
            kitty_keyboard_flags: Some(render.meta.kitty_keyboard_flags),
            focus_events: Some(render.meta.focus_events),
            image_placements: render.meta.image_placements,
            dnd_accept_mimes: render.meta.dnd_accept_mimes,
            sgr_pixels_mouse: Some(render.meta.sgr_pixels_mouse),
        };
        let frame = RenderFrame {
            header,
            ansi: render.ansi,
        };
        timeout(COMMAND_TIMEOUT, platform::render(self.writer, frame)).await??;
        Ok(())
    }

    async fn sync_pane_stream(&mut self) {
        if !self.pane_stream_enabled {
            return;
        }
        let tab = self.preview_tab.unwrap_or(self.active.location.tab);
        let handles = self.workspaces.preview_handles(&self.active, tab).await;
        self.pane_stream.sync(handles);
    }

    async fn set_preview_tab(&mut self, preview: &SetPreviewTab, id: Option<String>) -> Result<()> {
        let tab = match (|| -> std::result::Result<Option<Uuid>, ProtocolFault> {
            require_view(
                preview.expected_view_revision,
                self.active.route.view_revision,
            )?;
            preview.tab_id.as_deref().map(parse_id).transpose()
        })() {
            Ok(tab) => tab,
            Err(fault) => return self.fault(id, fault).await,
        };
        self.preview_tab = tab;
        self.sync_pane_stream().await;
        if id.is_some() {
            self.send(id, Body::Pong(Pong {})).await?;
        }
        Ok(())
    }

    async fn push_pane_preview(
        &mut self,
        pane_id: Uuid,
        handle: &TerminalHandle,
        version: u64,
    ) -> Result<()> {
        self.pane_stream.mark_sent(pane_id, version);
        let Ok(Ok((viewport, ansi))) = timeout(Duration::from_millis(150), handle.preview()).await
        else {
            return Ok(());
        };
        let header = RenderHeader {
            host_id: self.session.host_id.clone(),
            server_epoch: self.session.server_epoch.clone(),
            client_id: self.active.route.client_id.to_string(),
            view_revision: self.active.route.view_revision,
            render_generation: 1,
            frame_id: 1,
            base_frame_id: None,
            ansi_bytes: ansi.len() as u32,
            wheel_encoding: corvid_protocol::wire::WheelEncoding::Disabled.into(),
            alternate_screen: None,
            mouse_tracking: None,
            terminal_colors: None,
            pointer_shape: None,
            kitty_keyboard_flags: None,
            focus_events: None,
            image_placements: Vec::new(),
            dnd_accept_mimes: Vec::new(),
            sgr_pixels_mouse: None,
            preview: Some(PanePreviewFrame {
                pane_id: pane_id.to_string(),
                viewport: Some(WireViewport {
                    rows: viewport.rows.get().into(),
                    cols: viewport.cols.get().into(),
                    cell_width_px: None,
                    cell_height_px: None,
                }),
            }),
        };
        timeout(
            COMMAND_TIMEOUT,
            platform::render(self.writer, RenderFrame { header, ansi }),
        )
        .await??;
        Ok(())
    }

    async fn history(
        &mut self,
        request: &corvid_protocol::wire::ReadTerminalHistory,
    ) -> Result<corvid_protocol::wire::TerminalHistory, ProtocolFault> {
        let route = self.active.route;
        require_view(request.expected_view_revision, route.view_revision)?;
        let now = Instant::now();
        if self.last_history.is_some_and(|last| {
            now.duration_since(last) < corvid_protocol::TERMINAL_HISTORY_INTERVAL
        }) {
            return Err(ProtocolFault::new(
                "LimitExceeded",
                "terminal history reads are rate limited",
            ));
        }
        self.last_history = Some(now);
        self.active
            .terminal
            .history(route, request.shell_only)
            .await
    }

    async fn update_terminal_colors(
        &mut self,
        update: &corvid_protocol::wire::UpdateTerminalColors,
    ) -> Result<(), ProtocolFault> {
        let Some(token) = update.route_token.as_ref() else {
            return Err(invalid("missing route token"));
        };
        if parse_route(token)? != self.active.route {
            return Err(ProtocolFault::new(
                "StaleRoute",
                "terminal color update targeted an inactive route",
            ));
        }
        let Some(colors) = update.terminal_colors.as_ref() else {
            return Err(invalid("missing terminal colors"));
        };
        if !corvid_protocol::valid_terminal_colors(colors) {
            return Err(invalid("invalid terminal colors"));
        }
        self.active.terminal_colors = Some(Box::new(colors.clone()));
        self.workspaces
            .set_client_colors(self.active.route.client_id, colors.clone())
            .await;
        self.active
            .terminal
            .set_colors(self.active.route, colors.clone())
            .await
    }

    async fn send(&mut self, id: Option<String>, body: Body) -> Result<()> {
        send(self.session, self.writer, id, body).await
    }

    async fn fault(&mut self, id: Option<String>, fault: ProtocolFault) -> Result<()> {
        self.send(id, Body::Error(fault.into_wire())).await
    }
}

fn exact_destination(
    view: &corvid_protocol::wire::SelectView,
    revision: u64,
) -> Result<Destination, ProtocolFault> {
    require_view(view.expected_view_revision, revision)?;
    Ok(Destination::Exact(Location {
        workspace: parse_id(&view.workspace_id)?,
        tab: parse_id(&view.tab_id)?,
        pane: parse_id(&view.pane_id)?,
    }))
}

async fn create_destination(
    view: &CreateView,
    revision: u64,
) -> Result<Destination, ProtocolFault> {
    use corvid_protocol::wire::create_view::Target;

    require_view(view.expected_view_revision, revision)?;
    let custom_provider = view
        .agent_provider_id
        .as_deref()
        .map(|raw| {
            let id = corvid_core::agent::ProviderId::parse(raw)
                .ok_or_else(|| invalid("invalid agent_provider_id"))?;
            let registry = crate::provider_registry::ProviderRegistry::load_default();
            let program = registry
                .launch_program(&id)
                .ok_or_else(|| invalid("unknown or non-launchable agent_provider_id"))?
                .to_owned();
            let label = registry
                .display_name(&id)
                .unwrap_or_else(|| id.as_str())
                .to_owned();
            let provider = id.into_known_provider().unwrap_or(Provider::Terminal);
            Ok::<_, ProtocolFault>((provider, program, label))
        })
        .transpose()?;
    if let Some((provider, program, label)) = custom_provider {
        let target = match view
            .target
            .as_ref()
            .ok_or_else(|| invalid("missing view target"))?
        {
            Target::WorkspaceLabel(_) | Target::Workspace(_) => {
                return Err(invalid("agent launch requires a tab or pane target"));
            }
            Target::TabLabel(tab_label) => {
                crate::workspaces::LaunchTarget::CreateTab(tab_label.clone())
            }
            Target::SplitAxis(axis) => match SplitAxis::try_from(*axis) {
                Ok(SplitAxis::Horizontal) => {
                    crate::workspaces::LaunchTarget::Split(Axis::Horizontal)
                }
                Ok(SplitAxis::Vertical) => crate::workspaces::LaunchTarget::Split(Axis::Vertical),
                _ => return Err(invalid("invalid split axis")),
            },
            Target::SplitPane(split) => {
                let axis = match SplitAxis::try_from(split.axis) {
                    Ok(SplitAxis::Horizontal) => Axis::Horizontal,
                    Ok(SplitAxis::Vertical) => Axis::Vertical,
                    _ => return Err(invalid("invalid split axis")),
                };
                crate::workspaces::LaunchTarget::SplitPane(parse_id(&split.pane_id)?, axis)
            }
            Target::OpenPane(sel) => crate::workspaces::LaunchTarget::Open(parse_selection(sel)?),
        };
        return Ok(Destination::LaunchAgentId {
            target,
            provider,
            program,
            label,
        });
    }
    let provider = view
        .agent_provider
        .map(|id| {
            crate::provider::from_wire(id)
                .ok_or_else(|| invalid("unsupported managed agent provider"))
        })
        .transpose()?;
    match view
        .target
        .as_ref()
        .ok_or_else(|| invalid("missing view target"))?
    {
        Target::WorkspaceLabel(label) => {
            if provider.is_some() {
                return Err(invalid("agent launch requires a tab or pane target"));
            }
            Ok(Destination::CreateWorkspace(label.clone(), None))
        }
        Target::Workspace(workspace) => {
            if provider.is_some() {
                return Err(invalid("agent launch requires a tab or pane target"));
            }
            Ok(Destination::CreateWorkspace(
                workspace.label.clone(),
                Some(crate::directories::resolve(workspace.directory.clone()).await?),
            ))
        }
        Target::TabLabel(label) if label.is_empty() => match provider {
            Some(provider) => Ok(Destination::Tab(crate::terminal::TabCommand::LaunchAgent(
                provider, None,
            ))),
            None => Ok(Destination::Tab(crate::terminal::TabCommand::Create)),
        },
        Target::TabLabel(label) => Ok(Destination::CreateTab(label.clone(), provider)),
        Target::SplitAxis(axis) => match SplitAxis::try_from(*axis) {
            Ok(SplitAxis::Horizontal) => Ok(Destination::Split(Axis::Horizontal, provider)),
            Ok(SplitAxis::Vertical) => Ok(Destination::Split(Axis::Vertical, provider)),
            _ => Err(invalid("invalid split axis")),
        },
        Target::SplitPane(split) => {
            let axis = match SplitAxis::try_from(split.axis) {
                Ok(SplitAxis::Horizontal) => Axis::Horizontal,
                Ok(SplitAxis::Vertical) => Axis::Vertical,
                _ => return Err(invalid("invalid split axis")),
            };
            Ok(Destination::SplitPane(
                parse_id(&split.pane_id)?,
                axis,
                provider,
            ))
        }
        Target::OpenPane(view) => Ok(Destination::Open(parse_selection(view)?, provider)),
    }
}

fn parse_selection(view: &corvid_protocol::wire::ViewSelection) -> Result<Location, ProtocolFault> {
    Ok(Location {
        workspace: parse_id(&view.workspace_id)?,
        tab: parse_id(&view.tab_id)?,
        pane: parse_id(&view.pane_id)?,
    })
}

fn close_target(view: &CloseView, revision: u64) -> Result<CloseTarget, ProtocolFault> {
    require_view(view.expected_view_revision, revision)?;
    let workspace = parse_id(&view.workspace_id)?;
    match (&view.tab_id, &view.pane_id) {
        (None, None) => Ok(CloseTarget::Workspace(workspace)),
        (Some(tab), None) => Ok(CloseTarget::Tab {
            workspace,
            tab: parse_id(tab)?,
        }),
        (Some(tab), Some(pane)) => Ok(CloseTarget::Pane(Location {
            workspace,
            tab: parse_id(tab)?,
            pane: parse_id(pane)?,
        })),
        (None, Some(_)) => Err(invalid("closing a pane requires its tab ID")),
    }
}

fn require_view(expected: Option<u64>, current: u64) -> Result<(), ProtocolFault> {
    if expected != Some(current) {
        return Err(ProtocolFault::new(
            "StaleRoute",
            "view revision has changed",
        ));
    }
    Ok(())
}

fn parse_id(id: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(id).map_err(|_| invalid("invalid layout ID"))
}

fn command(client: Uuid, body: &Body) -> Result<Action, ProtocolFault> {
    match body {
        Body::InputChunk(input)
            if !input.data.is_empty() && input.data.len() <= MAX_INPUT_CHUNK =>
        {
            let route = input
                .route_token
                .as_ref()
                .ok_or_else(|| invalid("missing input route"))?;
            Ok(Action::Input {
                route: parse_route(route)?,
                sequence: input.input_sequence,
                bytes: input.data.clone(),
            })
        }
        Body::InputChunk(_) => Err(invalid("invalid input chunk size")),
        Body::PasteBegin(paste) => {
            let route = paste
                .route_token
                .as_ref()
                .ok_or_else(|| invalid("missing paste route"))?;
            Ok(Action::PasteBegin {
                route: parse_route(route)?,
                sequence: paste.input_sequence,
                id: paste_id(&paste.paste_id)?,
            })
        }
        Body::PasteChunk(paste)
            if !paste.data.is_empty() && paste.data.len() <= MAX_INPUT_CHUNK =>
        {
            Ok(Action::PasteChunk {
                id: paste_id(&paste.paste_id)?,
                bytes: paste.data.clone(),
            })
        }
        Body::PasteChunk(_) => Err(invalid("invalid paste chunk size")),
        Body::PasteEnd(paste) => Ok(Action::PasteEnd {
            id: paste_id(&paste.paste_id)?,
        }),
        Body::ResizeViewport(resize) if Uuid::parse_str(&resize.client_id) == Ok(client) => {
            Ok(Action::Resize {
                connection_generation: resize.connection_generation,
                viewport: viewport(resize.viewport.as_ref())?,
                cell_width_px: resize
                    .viewport
                    .as_ref()
                    .and_then(|v| v.cell_width_px)
                    .unwrap_or(0),
                cell_height_px: resize
                    .viewport
                    .as_ref()
                    .and_then(|v| v.cell_height_px)
                    .unwrap_or(0),
            })
        }
        Body::ResizeViewport(_) => Err(invalid("resize targets a different client")),
        Body::FrameApplied(frame) => Ok(Action::FrameApplied {
            generation: frame.render_generation,
            frame_id: frame.frame_id,
        }),
        Body::RedrawView(redraw) => Ok(Action::Redraw {
            view_revision: redraw
                .view_revision
                .filter(|revision| *revision > 0)
                .ok_or_else(|| invalid("missing redraw view revision"))?,
        }),
        Body::Ping(_) => Ok(Action::Ping),
        _ => Err(ProtocolFault::new(
            "UnsupportedCapability",
            "unavailable TUI command",
        )),
    }
}

async fn send(
    session: &Session,
    writer: &mut FrameWriter<WriteHalf>,
    request_id: Option<String>,
    body: Body,
) -> Result<()> {
    let envelope = session.envelope(request_id, body);
    timeout(COMMAND_TIMEOUT, writer.envelope(&envelope)).await??;
    Ok(())
}

async fn attach_target(attach: &Attach) -> Result<AttachTarget, ProtocolFault> {
    if attach.terminal_capabilities.len() > 64
        || !attach
            .terminal_capabilities
            .iter()
            .any(|capability| capability == "legacy_vt.v1")
    {
        return Err(ProtocolFault::new(
            "UnsupportedCapability",
            "TUI requires the legacy VT profile",
        ));
    }

    // Older clients can request the same conditional shell with the old flag.
    let launch_if_empty = attach.terminal_capabilities.iter().any(|capability| {
        matches!(
            capability.as_str(),
            DEFAULT_SHELL_CAPABILITY | LEGACY_DEFAULT_LAUNCH_CAPABILITY
        )
    });
    if launch_if_empty
        && (attach.workspace_id.is_some()
            || attach.tab_id.is_some()
            || attach.pane_id.is_some()
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || attach
                .launch
                .as_ref()
                .is_none_or(|launch| !launch.argv.is_empty() || launch.agent_provider.is_some()))
    {
        return Err(invalid(
            "default shell requires the default workspace and no program",
        ));
    }
    if attach.take_over
        && (attach.requested_role != AttachRole::Writer as i32
            || (attach.launch.is_some() && !launch_if_empty)
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || !attach
                .terminal_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::PANE_WRITERS_CAPABILITY))
    {
        return Err(invalid(
            "pane takeover requires a writer attach to an existing pane",
        ));
    }
    let pane_writer = attach
        .terminal_capabilities
        .iter()
        .any(|name| name == corvid_protocol::PANE_WRITERS_CAPABILITY);
    let issue_resume_token = pane_writer
        && attach
            .terminal_capabilities
            .iter()
            .any(|name| name == WRITER_RESUME_CAPABILITY);
    let resume_token = if let Some(token) = &attach.writer_resume_token {
        if !issue_resume_token
            || attach.take_over
            || attach.workspace_id.is_none()
            || attach.tab_id.is_none()
            || attach.pane_id.is_none()
            || attach.expected_terminal_id.is_none()
            || attach.launch.is_some()
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || attach.agent_run_id.is_some()
        {
            return Err(invalid("writer resume requires an exact terminal attach"));
        }
        Some(Uuid::from_slice(token).map_err(|_| invalid("invalid writer resume token"))?)
    } else {
        None
    };
    if attach.expected_terminal_id.is_some()
        && resume_token.is_none()
        && (!attach.take_over || attach.pane_id.is_none())
    {
        return Err(invalid(
            "terminal identity requires an exact pane takeover or resume",
        ));
    }
    if attach.agent_run_id.is_some()
        && (attach.take_over
            || attach.workspace_id.is_some()
            || attach.tab_id.is_some()
            || attach.pane_id.is_some()
            || attach.launch.is_some()
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || attach.requested_role != AttachRole::Writer as i32)
    {
        return Err(invalid("agent attach requires a run and a writer role"));
    }
    if let Some(colors) = &attach.terminal_colors
        && !corvid_protocol::valid_terminal_colors(colors)
    {
        return Err(invalid("invalid terminal colors"));
    }
    Ok(AttachTarget {
        agent_run: parse_optional_id(attach.agent_run_id.as_deref())?,
        workspace: parse_optional_id(attach.workspace_id.as_deref())?,
        tab: parse_optional_id(attach.tab_id.as_deref())?,
        pane: parse_optional_id(attach.pane_id.as_deref())?,
        new_workspace: attach.create_workspace.clone(),
        workspace_directory: match &attach.workspace_directory {
            Some(path) if attach.create_workspace.is_some() => {
                Some(crate::directories::resolve(path.clone()).await?)
            }
            Some(_) => return Err(invalid("a workspace folder requires workspace creation")),
            None => None,
        },
        fallback_directory: attach
            .fallback_directory
            .as_deref()
            .map(|bytes| {
                decode_os_string(bytes)
                    .map(PathBuf::from)
                    .ok_or_else(|| invalid("invalid fallback directory"))
            })
            .transpose()?,
        new_tab: attach.create_tab.clone(),
        take_over: attach.take_over,
        offer_recovery: attach.create_workspace.is_none()
            && attach.create_tab.is_none()
            && attach.agent_run_id.is_none()
            && attach.expected_terminal_id.is_none()
            && attach.requested_role == AttachRole::Writer as i32
            && attach
                .launch
                .as_ref()
                .is_none_or(|launch| launch.argv.is_empty() && launch.agent_provider.is_none())
            && attach
                .terminal_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::ATTACH_RECOVERY_CAPABILITY),
        expected_terminal: parse_optional_id(attach.expected_terminal_id.as_deref())?,
        resume_token,
        issue_resume_token,
        terminal_colors: attach.terminal_colors.clone().map(Box::new),
        keymap: Keymap {
            clipboard_write: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == CLIPBOARD_WRITE_CAPABILITY),
            terminal_notifications: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY),
            command_history: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == COMMAND_HISTORY_CAPABILITY),
            kitty_graphics: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == corvid_protocol::KITTY_GRAPHICS_CAPABILITY),
            kitty_dnd: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == corvid_protocol::KITTY_DND_CAPABILITY),
            workspace_ui: pane_writer
                && attach
                    .terminal_capabilities
                    .iter()
                    .any(|cap| cap == corvid_protocol::WORKSPACE_UI_CAPABILITY),
            naming: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == corvid_protocol::VIEW_TITLES_CAPABILITY),
            disconnect: attach
                .terminal_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::SESSION_CLIENTS_CAPABILITY),
            pane_writer,
            tabs: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == "tabs.v1"),
            pairing: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == PAIR_CAPABILITY),
            panes: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == CREATE_VIEW_CAPABILITY),
            close: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == CLOSE_VIEW_CAPABILITY),
            agent_launcher: true,
        },
        viewport: TuiViewport {
            outer: viewport(attach.viewport.as_ref())?,
            status_bar: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == STATUS_BAR_CAPABILITY),
            cell_width_px: attach
                .viewport
                .as_ref()
                .and_then(|v| v.cell_width_px)
                .unwrap_or(0),
            cell_height_px: attach
                .viewport
                .as_ref()
                .and_then(|v| v.cell_height_px)
                .unwrap_or(0),
        },
        launch: attach
            .launch
            .as_ref()
            .map(|command| launch(command, launch_if_empty))
            .transpose()?,
    })
}

fn parse_optional_id(id: Option<&str>) -> Result<Option<Uuid>, ProtocolFault> {
    id.map(Uuid::parse_str)
        .transpose()
        .map_err(|_| invalid("invalid layout ID"))
}

fn viewport(value: Option<&WireViewport>) -> Result<Viewport, ProtocolFault> {
    let value = value.ok_or_else(|| invalid("missing viewport"))?;
    let error = || {
        invalid(&format!(
            "viewport {}×{} requires 2–65535 columns and rows",
            value.cols, value.rows
        ))
    };
    let cols = u16::try_from(value.cols).map_err(|_| error())?;
    let rows = u16::try_from(value.rows).map_err(|_| error())?;
    Viewport::new(cols, rows).map_err(|_| error())
}

fn launch(command: &LaunchCommand, if_empty: bool) -> Result<Launch, ProtocolFault> {
    let provider = command
        .agent_provider
        .map(|id| {
            crate::provider::from_wire(id)
                .ok_or_else(|| invalid("unsupported managed agent provider"))
        })
        .transpose()?;
    let total: usize = command.argv.iter().map(Vec::len).sum();
    if command.argv.len() > 128
        || total > 64 * 1024
        || (provider.is_none() && command.argv.first().is_some_and(Vec::is_empty))
        || command.argv.iter().any(|arg| arg.contains(&0))
    {
        return Err(invalid("invalid launch arguments"));
    }
    let cwd = command
        .cwd
        .as_ref()
        .map(|bytes| {
            decode_os_string(bytes)
                .map(PathBuf::from)
                .ok_or_else(|| invalid("invalid launch working directory encoding"))
        })
        .transpose()?;
    if let Some(path) = &cwd
        && (!path.is_absolute()
            || command
                .cwd
                .as_ref()
                .is_some_and(|bytes| bytes.len() > 4096 || bytes.contains(&0)))
    {
        return Err(invalid("invalid launch working directory"));
    }
    Ok(Launch {
        argv: command
            .argv
            .iter()
            .map(|bytes| {
                decode_os_string(bytes).ok_or_else(|| invalid("invalid launch argument encoding"))
            })
            .collect::<Result<_, _>>()?,
        cwd,
        provider,
        if_empty,
        ..Default::default()
    })
}

fn wire_route(route: InputRoute) -> RouteToken {
    RouteToken {
        client_id: route.client_id.to_string(),
        connection_generation: route.connection_generation,
        view_revision: route.view_revision,
        terminal_id: route.terminal_id.to_string(),
        writer_lease_generation: route.writer_lease_generation,
    }
}

fn parse_route(route: &RouteToken) -> Result<InputRoute, ProtocolFault> {
    Ok(InputRoute {
        client_id: Uuid::parse_str(&route.client_id)
            .map_err(|_| invalid("invalid route client ID"))?,
        terminal_id: Uuid::parse_str(&route.terminal_id)
            .map_err(|_| invalid("invalid terminal ID"))?,
        connection_generation: route.connection_generation,
        view_revision: route.view_revision,
        writer_lease_generation: route.writer_lease_generation,
    })
}

fn invalid(message: &str) -> ProtocolFault {
    ProtocolFault::new("InvalidMessage", message)
}

fn paste_id(id: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(id).map_err(|_| invalid("invalid paste ID"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_core::agent::Provider;
    use corvid_protocol::wire::create_view::Target;
    use corvid_protocol::wire::{AgentProvider, SplitPane, ViewSelection};

    #[compio::test]
    async fn create_destination_handles_agent_provider_targets() {
        let pane_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();

        let new_tab = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: Some(AgentProvider::Claude as i32),
            agent_provider_id: None,
        };
        assert!(matches!(
            create_destination(&new_tab, 2).await,
            Ok(Destination::Tab(crate::terminal::TabCommand::LaunchAgent(
                Provider::Claude,
                None
            )))
        ));

        let split = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            agent_provider: Some(AgentProvider::Codex as i32),
            agent_provider_id: None,
        };
        assert!(matches!(
            create_destination(&split, 2).await,
            Ok(Destination::Split(Axis::Horizontal, Some(Provider::Codex)))
        ));

        let split_pane = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitPane(SplitPane {
                pane_id: pane_id.to_string(),
                axis: SplitAxis::Vertical as i32,
            })),
            agent_provider: Some(AgentProvider::Antigravity as i32),
            agent_provider_id: None,
        };
        assert!(matches!(
            create_destination(&split_pane, 2).await,
            Ok(Destination::SplitPane(
                id,
                Axis::Vertical,
                Some(Provider::Antigravity)
            )) if id == pane_id
        ));

        let open_pane = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::OpenPane(ViewSelection {
                workspace_id: workspace_id.to_string(),
                tab_id: tab_id.to_string(),
                pane_id: pane_id.to_string(),
            })),
            agent_provider: Some(AgentProvider::Claude as i32),
            agent_provider_id: None,
        };
        assert!(matches!(
            create_destination(&open_pane, 2).await,
            Ok(Destination::Open(_, Some(Provider::Claude)))
        ));

        let workspace_target = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::WorkspaceLabel("ws".into())),
            agent_provider: Some(AgentProvider::Claude as i32),
            agent_provider_id: None,
        };
        assert!(create_destination(&workspace_target, 2).await.is_err());

        let custom_ok = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: None,
            agent_provider_id: Some("claude".into()),
        };
        assert!(matches!(
            create_destination(&custom_ok, 2).await,
            Ok(Destination::LaunchAgentId { program, .. }) if program == "claude"
        ));

        let custom_bad = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: None,
            agent_provider_id: Some("nonexistent-provider".into()),
        };
        assert!(create_destination(&custom_bad, 2).await.is_err());
    }
}
