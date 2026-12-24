use std::time::{Duration, Instant};

use crate::runtime::executor::time::timeout;
use crate::runtime::platform::{FrameWriter, Stream, WriteHalf};
use anyhow::Result;
use corvid_async::{Semaphore, SemaphoreGuard, oneshot};
use corvid_core::layout::{CloseTarget, Location, TabPlacement};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attached, ClipboardWrite, Envelope, FocusViewTerminal, MoveTab, Pong, ReorderTab, TabMoved,
    TabReordered, TabStep, TerminalExited, ViewChanged, Viewport as WireViewport,
    WorkspaceClientsDisconnected, WorkspaceRestored,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY, COMMAND_TIMEOUT,
    CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY, MOVE_TAB_CAPABILITY, PANE_PREVIEW_CAPABILITY,
    PeerRole, ProtocolFault, STATUS_BAR_CAPABILITY, Session, TERMINAL_HISTORY_CAPABILITY,
    WRITER_RESUME_CAPABILITY,
};
use uuid::Uuid;

use crate::runtime::identity::Identity;
use crate::server::control::handshake;
use crate::server::incoming::Incoming;
use crate::sync::projection::selection;
use crate::terminal::{Action, Event};
use crate::workspaces::{Active, AttachFailure, Closed, Destination, FocusRecovery, Workspaces};

const CAPABILITIES: &[&str] = &[
    corvid_protocol::ATTACH_RECOVERY_CAPABILITY,
    corvid_protocol::PROGRAM_RESUME_CAPABILITY,
    corvid_protocol::VIEW_TITLES_CAPABILITY,
    "attach.v1",
    corvid_protocol::SESSION_CLIENTS_CAPABILITY,
    WRITER_RESUME_CAPABILITY,
    corvid_protocol::GRACEFUL_DETACH_CAPABILITY,
    corvid_protocol::PARK_TERMINAL_CAPABILITY,
    corvid_protocol::RESUME_ATTACH_CAPABILITY,
    "render.v1",
    "ping.v1",
    "paste.v1",
    "tabs.v1",
    "select_view.v1",
    CREATE_VIEW_CAPABILITY,
    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
    CLOSE_VIEW_CAPABILITY,
    PANE_PREVIEW_CAPABILITY,
    corvid_protocol::TAB_PREVIEW_CAPABILITY,
    TERMINAL_HISTORY_CAPABILITY,
    COMMAND_HISTORY_CAPABILITY,
    CLIPBOARD_WRITE_CAPABILITY,
    MOVE_TAB_CAPABILITY,
    corvid_protocol::REORDER_TAB_CAPABILITY,
    STATUS_BAR_CAPABILITY,
    corvid_protocol::WORKSPACE_UI_CAPABILITY,
    corvid_protocol::TUI_PALETTE_V2_CAPABILITY,
    corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY,
    corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY,
    corvid_protocol::KITTY_GRAPHICS_CAPABILITY,
    corvid_protocol::KITTY_DND_CAPABILITY,
    corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY,
    DEFAULT_SHELL_CAPABILITY,
];

mod pane_stream;
mod wire_decode;

use pane_stream::PaneStream;
use wire_decode::*;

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
                Ok(_) => crate::workspaces::directories::browse(query.clone()).await,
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
    let (disconnect, disconnected) = oneshot::channel();
    let target = match session.validate_request(&request) {
        Ok(Body::Attach(attach)) => {
            let pane_stream_enabled = attach
                .terminal_capabilities
                .iter()
                .any(|capability| capability == PANE_PREVIEW_CAPABILITY);
            attach_target(attach)
                .await
                .map(|target| (target, pane_stream_enabled))
        }
        Ok(_) => Err(invalid("expected Attach request")),
        Err(error) => Err(error),
    };
    let (active, pane_stream_enabled) = match target {
        Ok((target, pane_stream_enabled)) => {
            let active = workspaces.attach(client, target, Some(disconnect)).await;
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
        let request_id = request.request_id.clone();
        let body = match self.session.validate_request(&request) {
            Ok(body) => body,
            Err(fault) => {
                self.fault(request_id, fault).await?;
                return Ok(false);
            }
        };
        match body {
            Body::Detach(_) => return Ok(true),
            Body::GracefulDetach(detach) => {
                self.handle_graceful_detach(detach, request_id, client)
                    .await?;
                return Ok(true);
            }
            Body::SelectView(view) => self.handle_select_view(view, request_id).await?,
            Body::CreateView(view) => self.handle_create_view(view, request_id).await?,
            Body::RenameView(view) => self.handle_rename_view(view, request_id).await?,
            Body::CloseView(view) => return self.handle_close_view(view, request_id).await,
            Body::RestartTerminal(restart) => {
                self.handle_restart_terminal(restart, request_id).await?;
            }
            Body::FocusViewTerminal(target) => {
                return self.focus_own_terminal(target, request_id).await;
            }
            Body::SetPreviewTab(preview) => {
                self.set_preview_tab(preview, request_id).await?;
            }
            Body::ReadTerminalHistory(history) => {
                self.handle_read_history(history, request_id).await?;
            }
            Body::DisconnectWorkspaceClients(disconnect) => {
                self.handle_disconnect_clients(disconnect, request_id)
                    .await?;
            }
            Body::MoveTab(command) => self.handle_move_tab(command, request_id).await?,
            Body::ReorderTab(command) => self.handle_reorder_tab(command, request_id).await?,
            Body::UpdateTerminalColors(update) => {
                if let Err(fault) = self.update_terminal_colors(update).await {
                    self.fault(request_id, fault).await?;
                }
            }
            body => {
                let action = command(client, body).unwrap_or_else(Action::Rejected);
                self.active
                    .terminal
                    .action(client, request_id, action)
                    .await?;
            }
        }
        Ok(false)
    }

    async fn handle_graceful_detach(
        &mut self,
        detach: &corvid_protocol::wire::GracefulDetach,
        request_id: Option<String>,
        client: Uuid,
    ) -> Result<()> {
        self.active.events.close();
        let body = match self.active.terminal.retire_view(self.active.route).await {
            Ok(()) => Body::Detach(corvid_protocol::wire::Detach {}),
            Err(error) => Body::Error(error.into_wire()),
        };
        self.workspaces.release(client).await;
        let can_park = detach.keep_connection
            && self
                .session
                .capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::PARK_TERMINAL_CAPABILITY)
            && matches!(body, Body::Detach(_));
        let body = if can_park && let Some(permit) = PARKED_TERMINALS.try_acquire() {
            self.parked = Some(permit);
            Body::Pong(Pong {})
        } else {
            body
        };
        self.send(request_id, body).await
    }

    async fn handle_select_view(
        &mut self,
        view: &corvid_protocol::wire::SelectView,
        request_id: Option<String>,
    ) -> Result<()> {
        match exact_destination(view, self.active.route.view_revision) {
            Ok(destination) => self.switch(destination, request_id, false).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_create_view(
        &mut self,
        view: &corvid_protocol::wire::CreateView,
        request_id: Option<String>,
    ) -> Result<()> {
        match create_destination(view, self.active.route.view_revision).await {
            Ok(destination) => self.switch(destination, request_id, false).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_rename_view(
        &mut self,
        view: &corvid_protocol::wire::RenameView,
        request_id: Option<String>,
    ) -> Result<()> {
        let result =
            match require_view(view.expected_view_revision, self.active.route.view_revision) {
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
                    request_id,
                    Body::ViewRenamed(corvid_protocol::wire::ViewRenamed {}),
                )
                .await
            }
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_close_view(
        &mut self,
        view: &corvid_protocol::wire::CloseView,
        request_id: Option<String>,
    ) -> Result<bool> {
        match close_target(view, self.active.route.view_revision) {
            Ok(target) => self.close(target, request_id, false).await,
            Err(fault) => {
                self.fault(request_id, fault).await?;
                Ok(false)
            }
        }
    }

    async fn handle_restart_terminal(
        &mut self,
        restart: &corvid_protocol::wire::RestartTerminal,
        request_id: Option<String>,
    ) -> Result<()> {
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
                    request_id,
                    Body::TerminalRestarted(corvid_protocol::wire::TerminalRestarted {
                        terminal_id: new_id.to_string(),
                        route_token: Some(route_token),
                    }),
                )
                .await
            }
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_read_history(
        &mut self,
        history: &corvid_protocol::wire::ReadTerminalHistory,
        request_id: Option<String>,
    ) -> Result<()> {
        match self.history(history).await {
            Ok(history) => self.send(request_id, Body::TerminalHistory(history)).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_disconnect_clients(
        &mut self,
        disconnect: &corvid_protocol::wire::DisconnectWorkspaceClients,
        request_id: Option<String>,
    ) -> Result<()> {
        match require_view(
            disconnect.expected_view_revision,
            self.active.route.view_revision,
        ) {
            Ok(()) => self.disconnect_others(request_id).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_move_tab(
        &mut self,
        command: &MoveTab,
        request_id: Option<String>,
    ) -> Result<()> {
        match self.move_tab(command).await {
            Ok(moved) => self.send(request_id, Body::TabMoved(moved)).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_reorder_tab(
        &mut self,
        command: &ReorderTab,
        request_id: Option<String>,
    ) -> Result<()> {
        match self.reorder_tab(command).await {
            Ok(reordered) => self.send(request_id, Body::TabReordered(reordered)).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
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
            Event::RenameTab { route, tab, name } if route == self.active.route => {
                self.event_rename_tab(tab, name).await?;
            }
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
            Event::TerminalDndRequest { route, request } if route == self.active.route => {
                self.send(None, Body::TerminalDndRequest(request)).await?;
            }
            Event::TerminalImage { route, image } if route == self.active.route => {
                self.send(None, Body::TerminalImage(image)).await?;
            }
            Event::Render(render) if render.route == self.active.route => {
                self.render(*render).await?;
            }
            Event::ViewChanged {
                route,
                viewport,
                cell_width_px,
                cell_height_px,
            } => {
                self.event_view_changed(route, viewport, cell_width_px, cell_height_px)
                    .await?;
            }
            Event::Exited {
                terminal_id,
                status,
            } => return self.event_exited(terminal_id, status).await,
            Event::Error { request_id, fault } => self.fault(request_id, fault).await?,
            Event::Pong { request_id } => self.send(request_id, Body::Pong(Pong {})).await?,
            Event::Detached => {
                self.send(None, Body::Detach(corvid_protocol::wire::Detach {}))
                    .await?;
                return Ok(true);
            }
            Event::Tab(command) => self.switch(Destination::Tab(command), None, true).await?,
            Event::InvokePlugin {
                route,
                plugin_id,
                action_id,
                title,
                allow_panes,
            } if route == self.active.route => {
                self.event_invoke_plugin(route, plugin_id, action_id, title, allow_panes)
                    .await?;
            }
            Event::Click(pane, mouse) => self.event_click(pane, mouse).await?,
            Event::Close(target) => return self.close(target, None, true).await,
            Event::Restart(location) => self.event_restart(location).await?,
            Event::DisconnectOthers => self.disconnect_others(None).await?,
            Event::RenameTab { .. }
            | Event::ClipboardWrite { .. }
            | Event::TerminalNotification { .. }
            | Event::TerminalDndRequest { .. }
            | Event::TerminalImage { .. }
            | Event::Render(_)
            | Event::InvokePlugin { .. } => {}
        }
        Ok(false)
    }

    async fn event_rename_tab(&mut self, tab: Option<Uuid>, name: String) -> Result<()> {
        let result = match tab {
            Some(tab_id) => {
                self.workspaces
                    .rename_tab_at(&self.active, tab_id, name)
                    .await
            }
            None => self.workspaces.rename_tab(&self.active, name).await,
        };
        if let Err(fault) = result {
            self.fault(None, fault).await?;
        }
        Ok(())
    }

    async fn event_view_changed(
        &mut self,
        route: corvid_core::InputRoute,
        viewport: corvid_core::Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        self.active.route = route;
        self.active.viewport.outer = viewport;
        self.active.viewport.cell_width_px = cell_width_px;
        self.active.viewport.cell_height_px = cell_height_px;
        self.workspaces.record_view(&self.active).await;
        self.view_changed(None, false).await
    }

    async fn event_exited(
        &mut self,
        terminal_id: Uuid,
        status: portable_pty::ExitStatus,
    ) -> Result<bool> {
        if terminal_id != self.active.route.terminal_id {
            return Ok(false);
        }
        match self
            .workspaces
            .close_exited(&self.active, terminal_id)
            .await
        {
            Ok(Closed::Switched(switched)) => {
                self.active = switched.active;
                self.view_changed(None, switched.paste_discarded).await?;
                Ok(false)
            }
            Ok(Closed::Detached | Closed::Unchanged) | Err(_) => {
                let exited = TerminalExited {
                    terminal_id: terminal_id.to_string(),
                    exit_code: status.exit_code(),
                    signal: status.signal().map(str::to_owned),
                };
                self.send(None, Body::TerminalExited(exited)).await?;
                Ok(true)
            }
        }
    }

    async fn event_invoke_plugin(
        &mut self,
        route: corvid_core::InputRoute,
        plugin_id: String,
        action_id: String,
        title: String,
        allow_panes: bool,
    ) -> Result<()> {
        match self
            .workspaces
            .invoke_plugin_command(plugin_id.clone(), action_id)
            .await
        {
            Ok(Some(req)) if !corvid_protocol::valid_launcher_argv(&req.argv) => {
                let notice = format!("Plugin '{plugin_id}' provided an invalid launch command.");
                self.active
                    .terminal
                    .finish_plugin_invoke(route, notice)
                    .await?;
            }
            Ok(Some(req)) => {
                let axis = match req.target {
                    corvid_extension_host::PluginLaunchTarget::SplitHorizontal if allow_panes => {
                        Some(corvid_core::layout::Axis::Horizontal)
                    }
                    corvid_extension_host::PluginLaunchTarget::SplitVertical if allow_panes => {
                        Some(corvid_core::layout::Axis::Vertical)
                    }
                    _ => None,
                };
                let cmd = crate::terminal::TabCommand::Launch {
                    launch: crate::terminal::Launch {
                        argv: req.argv.into_iter().map(std::ffi::OsString::from).collect(),
                        display_label: Some(req.label),
                        use_shell_env: true,
                        ..Default::default()
                    },
                    axis,
                };
                self.switch(Destination::Tab(cmd), None, true).await?;
            }
            Ok(None) => {
                self.active
                    .terminal
                    .finish_plugin_invoke(route, format!("Ran {title}"))
                    .await?;
            }
            Err(message) => {
                self.active
                    .terminal
                    .finish_plugin_invoke(route, message)
                    .await?;
            }
        }
        Ok(())
    }

    async fn event_click(&mut self, pane: Uuid, mouse: crate::terminal::Mouse) -> Result<()> {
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
        Ok(())
    }

    async fn event_restart(&mut self, location: Location) -> Result<()> {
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
                    self.view_changed(None, false).await?;
                }
            }
            Err(fault) => self.fault(None, fault).await?,
        }
        Ok(())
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

    async fn focus_own_terminal(
        &mut self,
        target: &FocusViewTerminal,
        request_id: Option<String>,
    ) -> Result<bool> {
        let target = (|| {
            require_view(
                target.expected_view_revision,
                self.active.route.view_revision,
            )?;
            let terminal = parse_id(&target.terminal_id)?;
            let view = target
                .expected_location
                .as_ref()
                .ok_or_else(|| invalid("missing terminal location"))?;
            let location = parse_selection(view)?;
            Ok((terminal, location))
        })();
        let (terminal, location) = match target {
            Ok(target) => target,
            Err(fault) => {
                self.fault(request_id, fault).await?;
                return Ok(false);
            }
        };
        match self
            .workspaces
            .focus_own_terminal(&self.active, terminal, location)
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
