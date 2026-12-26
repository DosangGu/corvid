use std::time::{Duration, Instant};

use crate::runtime::executor::time::timeout;
use crate::runtime::platform::{FrameWriter, Stream, WriteHalf};
use anyhow::Result;
use corvid_async::{Semaphore, SemaphoreGuard, oneshot};
use corvid_core::layout::{CloseTarget, Location, PanePlacement, TabPlacement};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attached, ClipboardWrite, Envelope, FocusViewTerminal, MoveTab, PaneArrangeEdge,
    PluginPaneUpdated, Pong, RearrangeTabPanes, RenderHeader, ReorderTab, SetTabAutoTitle,
    TabAutoTitleUpdated, TabMoved, TabPanesRearranged, TabReordered, TabStep, TerminalExited,
    UpdatePluginPane, ViewChanged, Viewport as WireViewport, WorkspaceClientsDisconnected,
    WorkspaceRestored,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY, COMMAND_TIMEOUT,
    CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY, MOVE_TAB_CAPABILITY, PANE_PREVIEW_CAPABILITY,
    PLUGIN_PANES_CAPABILITY, PeerRole, ProtocolFault, RenderFrame, STATUS_BAR_CAPABILITY, Session,
    TERMINAL_HISTORY_CAPABILITY, WRITER_RESUME_CAPABILITY,
};
use uuid::Uuid;

use crate::runtime::identity::Identity;
use crate::server::control::handshake;
use crate::server::incoming::Incoming;
use crate::sync::projection::selection;
use crate::terminal::{Action, Event};
use crate::workspaces::{
    Active, AttachFailure, ClientRoute, Closed, Destination, FocusRecovery, TabPaneRearrange,
    Workspaces,
};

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
    PLUGIN_PANES_CAPABILITY,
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
            attach_target(attach).await.map(|target| {
                let workspace_ui = target.keymap.workspace_ui;
                let plugin_panes_enabled = target.plugin_panes_enabled;
                (
                    target,
                    pane_stream_enabled,
                    workspace_ui,
                    plugin_panes_enabled,
                )
            })
        }
        Ok(_) => Err(invalid("expected Attach request")),
        Err(error) => Err(error),
    };
    let (active, pane_stream_enabled, workspace_ui, plugin_panes_enabled) = match target {
        Ok((target, pane_stream_enabled, workspace_ui, plugin_panes_enabled)) => {
            let active = workspaces.attach(client, target, Some(disconnect)).await;
            (
                active,
                pane_stream_enabled,
                workspace_ui,
                plugin_panes_enabled,
            )
        }
        Err(error) => (Err(error.into()), false, false, false),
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
            workspace_ui,
            plugin_panes_enabled,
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
    let workspace_ui = client_events.workspace_ui;
    let plugin_panes_enabled = client_events.plugin_panes_enabled;
    let display_rx = workspaces.subscribe_display();
    TuiConnection {
        session,
        writer,
        active,
        workspaces,
        client_events,
        preview_tab: None,
        pane_stream_enabled,
        workspace_ui,
        plugin_panes_enabled,
        display_rx,
        plugin_tui_render_gen: 1,
        plugin_tui_frame_id: 0,
        plugin_tui_leader: false,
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
    workspace_ui: bool,
    plugin_panes_enabled: bool,
    display_rx: corvid_async::watch::Receiver<crate::sync::metadata::DisplayLayout>,
    plugin_tui_render_gen: u64,
    plugin_tui_frame_id: u64,
    plugin_tui_leader: bool,
    pane_stream: PaneStream,
    last_history: Option<Instant>,
    parked: ParkedTerminal,
}

struct ClientEvents {
    disconnected: oneshot::Receiver<()>,
    pane_stream_enabled: bool,
    workspace_ui: bool,
    plugin_panes_enabled: bool,
}

impl TuiConnection<'_> {
    async fn run(mut self, incoming: &mut Incoming) -> Result<ParkedTerminal> {
        self.sync_pane_stream().await;
        let renders_plugin_tui = !self.workspace_ui && !self.pane_stream_enabled;
        if self.active.is_plugin_pane() && renders_plugin_tui {
            self.render_plugin_tui().await?;
        }
        loop {
            if self.active.is_plugin_pane() {
                let watch_display = renders_plugin_tui;
                corvid_async::select! {
                    biased;
                    _ = &mut self.client_events.disconnected => {
                        self.send(None, Body::Detach(corvid_protocol::wire::Detach {})).await?;
                        return Ok(None);
                    }
                    request = incoming.requests.recv() => {
                        let Some(request) = request else { return Ok(None) };
                        if self.request(request?).await? { return Ok(self.parked) }
                    }
                    changed = self.display_rx.changed(), if watch_display => {
                        if changed.is_ok() {
                            self.render_plugin_tui().await?;
                        }
                    }
                    ready = self.pane_stream.next_ready() => {
                        if let Some((pane_id, handle, version)) = ready {
                            self.push_pane_preview(pane_id, &handle, version).await?;
                        }
                    }
                }
            } else {
                let events = self
                    .active
                    .terminal_events_mut()
                    .expect("terminal active must have event receiver");
                let mut detached = false;
                let mut next_event = None;
                let mut next_req = None;
                let mut next_preview = None;
                corvid_async::select! {
                    biased;
                    _ = &mut self.client_events.disconnected => {
                        events.close();
                        detached = true;
                    }
                    event = events.recv() => {
                        next_event = Some(event);
                    }
                    request = incoming.requests.recv() => {
                        next_req = Some(request);
                    }
                    ready = self.pane_stream.next_ready() => {
                        next_preview = ready;
                    }
                }
                if detached {
                    self.send(None, Body::Detach(corvid_protocol::wire::Detach {}))
                        .await?;
                    return Ok(None);
                }
                if let Some(event) = next_event {
                    let Some(event) = event else { return Ok(None) };
                    if self.event(event).await? {
                        return Ok(None);
                    }
                } else if let Some(request) = next_req {
                    let Some(request) = request else {
                        return Ok(None);
                    };
                    if self.request(request?).await? {
                        return Ok(self.parked);
                    }
                } else if let Some((pane_id, handle, version)) = next_preview {
                    self.push_pane_preview(pane_id, &handle, version).await?;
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
            Body::RearrangeTabPanes(command) => {
                self.handle_rearrange_tab_panes(command, request_id).await?;
            }
            Body::SetTabAutoTitle(command) => {
                self.handle_set_tab_auto_title(command, request_id).await?;
            }
            Body::UpdatePluginPane(update) => {
                self.handle_update_plugin_pane(update, request_id).await?;
            }
            Body::UpdateTerminalColors(update) => {
                if let Err(fault) = self.update_terminal_colors(update).await {
                    self.fault(request_id, fault).await?;
                }
            }
            body => {
                if let Some((terminal, _)) = self.active.terminal_handle() {
                    let terminal = terminal.clone();
                    let action = command(client, body).unwrap_or_else(Action::Rejected);
                    terminal.action(client, request_id, action).await?;
                } else if self.handle_plugin_active_body(body, request_id).await? {
                    return Ok(true);
                }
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
        let retire_result = if let Some((terminal, route)) = self.active.terminal_handle() {
            let terminal = terminal.clone();
            if let Some(events) = self.active.terminal_events_mut() {
                events.close();
            }
            terminal.retire_view(route).await
        } else {
            Ok(())
        };
        let body = match retire_result {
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
        match create_destination(
            view,
            self.active.route.view_revision,
            self.plugin_panes_enabled,
        )
        .await
        {
            Ok(destination) => self.switch(destination, request_id, false).await,
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn handle_update_plugin_pane(
        &mut self,
        update: &UpdatePluginPane,
        request_id: Option<String>,
    ) -> Result<()> {
        let parsed = (|| -> Result<_, ProtocolFault> {
            require_view(
                update.expected_view_revision,
                self.active.route.view_revision,
            )?;
            let location = update
                .location
                .as_ref()
                .ok_or_else(|| invalid("missing plugin pane location"))
                .and_then(parse_selection)?;
            let title = if update.clear_title {
                Some(None)
            } else if let Some(raw) = &update.title {
                if !corvid_protocol::valid_plugin_pane_title(raw) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "invalid plugin pane title",
                    ));
                }
                Some(Some(raw.clone()))
            } else {
                None
            };
            let state_json = if update.clear_state_json {
                Some(None)
            } else if let Some(raw) = &update.state_json {
                if !corvid_protocol::valid_plugin_pane_state_json(raw) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "invalid plugin pane state_json",
                    ));
                }
                Some(Some(raw.clone()))
            } else {
                None
            };
            let status_summary = if update.clear_status_summary {
                Some(None)
            } else if let Some(raw) = &update.status_summary {
                if !corvid_protocol::valid_pane_status_summary(raw) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "invalid plugin pane status_summary",
                    ));
                }
                Some(Some(raw.clone()))
            } else {
                None
            };
            Ok((location, title, state_json, status_summary))
        })();
        let (location, title, state_json, status_summary) = match parsed {
            Ok(values) => values,
            Err(fault) => return self.fault(request_id, fault).await,
        };
        match self
            .workspaces
            .update_plugin_pane(&self.active, location, title, state_json, status_summary)
            .await
        {
            Ok(()) => {
                self.send(request_id, Body::PluginPaneUpdated(PluginPaneUpdated {}))
                    .await
            }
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
                    self.active.route = crate::workspaces::ClientRoute::from(route);
                }
                let route_token = wire_route(
                    new_route.map_or(self.active.route, crate::workspaces::ClientRoute::from),
                );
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

    async fn handle_rearrange_tab_panes(
        &mut self,
        command: &RearrangeTabPanes,
        request_id: Option<String>,
    ) -> Result<()> {
        match self.rearrange_tab_panes(command).await {
            Ok(rearranged) => {
                self.send(request_id, Body::TabPanesRearranged(rearranged))
                    .await
            }
            Err(fault) => self.fault(request_id, fault).await,
        }
    }

    async fn rearrange_tab_panes(
        &self,
        command: &RearrangeTabPanes,
    ) -> Result<TabPanesRearranged, ProtocolFault> {
        use corvid_protocol::wire::rearrange_tab_panes::Operation;

        let route = self.active.route;
        require_view(command.expected_view_revision, route.view_revision)?;
        let workspace = parse_id(&command.workspace_id)?;
        let tab = parse_id(&command.tab_id)?;
        let operation = match &command.operation {
            Some(Operation::FlipSplitAxis(op)) => {
                TabPaneRearrange::FlipSplitAxis(parse_id(&op.pane_id)?)
            }
            Some(Operation::SwapPanes(op)) => {
                TabPaneRearrange::SwapPanes(parse_id(&op.pane_a_id)?, parse_id(&op.pane_b_id)?)
            }
            Some(Operation::MovePane(op)) => {
                let placement = match PaneArrangeEdge::try_from(op.edge) {
                    Ok(PaneArrangeEdge::Swap) => PanePlacement::Swap,
                    Ok(PaneArrangeEdge::Left) => PanePlacement::Left,
                    Ok(PaneArrangeEdge::Right) => PanePlacement::Right,
                    Ok(PaneArrangeEdge::Top) => PanePlacement::Top,
                    Ok(PaneArrangeEdge::Bottom) => PanePlacement::Bottom,
                    _ => return Err(invalid("invalid pane arrange edge")),
                };
                TabPaneRearrange::MovePane {
                    source: parse_id(&op.source_pane_id)?,
                    target: parse_id(&op.target_pane_id)?,
                    placement,
                }
            }
            None => return Err(invalid("missing tab pane rearrange operation")),
        };
        let commit_sequence = self
            .workspaces
            .rearrange_tab_panes(route, workspace, tab, operation)
            .await?;
        Ok(TabPanesRearranged { commit_sequence })
    }

    async fn handle_set_tab_auto_title(
        &mut self,
        command: &SetTabAutoTitle,
        request_id: Option<String>,
    ) -> Result<()> {
        let parsed = (|| -> Result<_, ProtocolFault> {
            require_view(
                command.expected_view_revision,
                self.active.route.view_revision,
            )?;
            let location = command
                .location
                .as_ref()
                .ok_or_else(|| invalid("missing tab auto title location"))
                .and_then(parse_selection)?;
            let title = if command.clear {
                None
            } else {
                let raw = command
                    .title
                    .as_deref()
                    .ok_or_else(|| invalid("missing tab auto title"))?;
                if !corvid_protocol::valid_plugin_pane_title(raw) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "invalid tab auto title",
                    ));
                }
                Some(raw.to_owned())
            };
            Ok((location, title))
        })();
        match parsed {
            Ok((location, title)) => {
                match self
                    .workspaces
                    .set_tab_auto_title(&self.active, location, title)
                    .await
                {
                    Ok(()) => {
                        self.send(
                            request_id,
                            Body::TabAutoTitleUpdated(TabAutoTitleUpdated {}),
                        )
                        .await
                    }
                    Err(fault) => self.fault(request_id, fault).await,
                }
            }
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
            Event::RenameTab { route, tab, name }
                if ClientRoute::from(route) == self.active.route =>
            {
                self.event_rename_tab(tab, name).await?;
            }
            Event::ClipboardWrite {
                route,
                text,
                user_initiated,
            } if ClientRoute::from(route) == self.active.route
                && corvid_protocol::valid_clipboard_text(&text) =>
            {
                self.send(
                    None,
                    Body::ClipboardWrite(ClipboardWrite {
                        route_token: Some(wire_route(ClientRoute::from(route))),
                        text,
                        user_initiated,
                    }),
                )
                .await?;
            }
            Event::TerminalNotification {
                route,
                mut notification,
            } if ClientRoute::from(route) == self.active.route => {
                notification.route_token = Some(wire_route(ClientRoute::from(route)));
                notification.terminal_id = route.terminal_id.to_string();
                if corvid_protocol::valid_terminal_notification(&notification) {
                    self.send(None, Body::TerminalNotification(notification))
                        .await?;
                }
            }
            Event::TerminalDndRequest { route, request }
                if ClientRoute::from(route) == self.active.route =>
            {
                self.send(None, Body::TerminalDndRequest(request)).await?;
            }
            Event::TerminalImage { route, image }
                if ClientRoute::from(route) == self.active.route =>
            {
                self.send(None, Body::TerminalImage(image)).await?;
            }
            Event::Render(render) if ClientRoute::from(render.route) == self.active.route => {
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
            } if ClientRoute::from(route) == self.active.route => {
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
        self.active.route = ClientRoute::from(route);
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
        if self.active.route.terminal_id != Some(terminal_id) {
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
                if let Some((terminal, _)) = self.active.terminal_handle() {
                    terminal.finish_plugin_invoke(route, notice).await?;
                }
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
                if let Some((terminal, _)) = self.active.terminal_handle() {
                    terminal
                        .finish_plugin_invoke(route, format!("Ran {title}"))
                        .await?;
                }
            }
            Err(message) => {
                if let Some((terminal, _)) = self.active.terminal_handle() {
                    terminal.finish_plugin_invoke(route, message).await?;
                }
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
        if self.active.location == destination
            && let Some((terminal, route)) = self.active.terminal_handle()
        {
            let terminal = terminal.clone();
            terminal
                .action(route.client_id, None, Action::MouseClick { route, mouse })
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
                    self.active.route = ClientRoute::from(route);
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
                if modal && let Some((terminal, route)) = self.active.terminal_handle() {
                    terminal.resume(route).await?;
                }
                if request_id.is_some() {
                    self.view_changed(request_id, false).await?;
                }
            }
            Err(fault) => {
                if modal && let Some((terminal, route)) = self.active.terminal_handle() {
                    terminal.resume(route).await?;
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
                if modal && let Some((terminal, route)) = self.active.terminal_handle() {
                    terminal.resume(route).await?;
                }
                self.view_changed(request_id, false).await?;
            }
            Ok(Closed::Detached) => {
                self.send(request_id, Body::Detach(corvid_protocol::wire::Detach {}))
                    .await?;
                return Ok(true);
            }
            Err(fault) => {
                if modal && let Some((terminal, route)) = self.active.terminal_handle() {
                    terminal.resume(route).await?;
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
        self.plugin_tui_leader = false;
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
        self.send(request_id, Body::ViewChanged(view)).await?;
        if self.active.is_plugin_pane() && !self.workspace_ui && !self.pane_stream_enabled {
            self.render_plugin_tui().await?;
        }
        Ok(())
    }

    async fn history(
        &mut self,
        request: &corvid_protocol::wire::ReadTerminalHistory,
    ) -> Result<corvid_protocol::wire::TerminalHistory, ProtocolFault> {
        let Some((terminal, route)) = self.active.terminal_handle() else {
            return Err(ProtocolFault::new(
                "NoTerminal",
                "plugin pane has no terminal history",
            ));
        };
        let terminal = terminal.clone();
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
        terminal.history(route, request.shell_only).await
    }

    async fn update_terminal_colors(
        &mut self,
        update: &corvid_protocol::wire::UpdateTerminalColors,
    ) -> Result<(), ProtocolFault> {
        let Some(token) = update.route_token.as_ref() else {
            return Err(invalid("missing route token"));
        };
        if parse_client_route(token)? != self.active.route {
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
        if let Some((terminal, route)) = self.active.terminal_handle() {
            let terminal = terminal.clone();
            terminal.set_colors(route, colors.clone()).await?;
        }
        Ok(())
    }

    async fn handle_plugin_active_body(
        &mut self,
        body: &Body,
        request_id: Option<String>,
    ) -> Result<bool> {
        match body {
            Body::Ping(_) => {
                self.send(request_id, Body::Pong(Pong {})).await?;
            }
            Body::FrameApplied(_) => {}
            Body::ResizeViewport(resize)
                if Uuid::parse_str(&resize.client_id) == Ok(self.active.route.client_id) =>
            {
                match viewport(resize.viewport.as_ref()) {
                    Ok(outer) => {
                        self.active.viewport.outer = outer;
                        self.active.viewport.cell_width_px = resize
                            .viewport
                            .as_ref()
                            .and_then(|v| v.cell_width_px)
                            .unwrap_or(0);
                        self.active.viewport.cell_height_px = resize
                            .viewport
                            .as_ref()
                            .and_then(|v| v.cell_height_px)
                            .unwrap_or(0);
                        self.workspaces.record_view(&self.active).await;
                        if !self.workspace_ui && !self.pane_stream_enabled {
                            self.render_plugin_tui().await?;
                        }
                    }
                    Err(fault) => self.fault(request_id, fault).await?,
                }
            }
            Body::ResizeViewport(_) => {
                self.fault(request_id, invalid("resize targets a different client"))
                    .await?;
            }
            Body::RedrawView(_) => {
                if !self.workspace_ui && !self.pane_stream_enabled {
                    self.render_plugin_tui().await?;
                }
            }
            Body::InputChunk(input) => {
                let Some(token) = input.route_token.as_ref() else {
                    self.fault(request_id, invalid("missing input route"))
                        .await?;
                    return Ok(false);
                };
                match parse_client_route(token) {
                    Ok(route) if route == self.active.route => {
                        if self.workspace_ui {
                            self.fault(
                                request_id,
                                ProtocolFault::new(
                                    "NoTerminal",
                                    "no terminal is active in this pane",
                                ),
                            )
                            .await?;
                        } else {
                            return self.handle_plugin_tui_input(&input.data).await;
                        }
                    }
                    Ok(_) => {
                        self.fault(
                            request_id,
                            ProtocolFault::new(
                                "StaleRoute",
                                "input targeted an inactive or retired route",
                            ),
                        )
                        .await?;
                    }
                    Err(fault) => self.fault(request_id, fault).await?,
                }
            }
            Body::PasteBegin(_) | Body::PasteChunk(_) | Body::PasteEnd(_) | Body::TuiAction(_) => {
                self.fault(
                    request_id,
                    ProtocolFault::new("NoTerminal", "no terminal is active in this pane"),
                )
                .await?;
            }
            _ => {
                self.fault(
                    request_id,
                    ProtocolFault::new("UnsupportedCapability", "unavailable TUI command"),
                )
                .await?;
            }
        }
        Ok(false)
    }

    async fn handle_plugin_tui_input(&mut self, bytes: &[u8]) -> Result<bool> {
        for &byte in bytes {
            if self.plugin_tui_leader {
                self.plugin_tui_leader = false;
                match byte {
                    b'q' => {
                        self.send(None, Body::Detach(corvid_protocol::wire::Detach {}))
                            .await?;
                        return Ok(true);
                    }
                    b'n' => {
                        self.switch(
                            Destination::Tab(crate::terminal::TabCommand::Next),
                            None,
                            true,
                        )
                        .await?;
                    }
                    b'p' => {
                        self.switch(
                            Destination::Tab(crate::terminal::TabCommand::Previous),
                            None,
                            true,
                        )
                        .await?;
                    }
                    b']' | b'[' | b'\t' => {
                        self.switch(
                            Destination::Tab(crate::terminal::TabCommand::NextPane),
                            None,
                            true,
                        )
                        .await?;
                    }
                    b'x' => {
                        if self
                            .close(CloseTarget::Pane(self.active.location), None, true)
                            .await?
                        {
                            return Ok(true);
                        }
                    }
                    b'c' => {
                        self.switch(
                            Destination::Tab(crate::terminal::TabCommand::Create),
                            None,
                            true,
                        )
                        .await?;
                    }
                    _ => {}
                }
            } else if byte == corvid_core::KEY_LEADER {
                self.plugin_tui_leader = true;
            }
        }
        Ok(false)
    }

    async fn render_plugin_tui(&mut self) -> Result<()> {
        let display = self.display_rx.borrow_and_update().clone();
        let handles = self
            .workspaces
            .preview_handles(&self.active, self.active.location.tab)
            .await;
        let mut screens = std::collections::HashMap::with_capacity(handles.len());
        for (pane_id, handle) in handles {
            if let Some(rx) = handle.try_preview_snapshot()
                && let Ok(Ok((_viewport, screen))) = rx.await
            {
                screens.insert(pane_id, screen);
            }
        }
        let ansi = crate::terminal::render_plugin_tui_frame(
            self.active.viewport.outer,
            self.active.location,
            &display,
            &screens,
        );
        self.plugin_tui_render_gen = self.plugin_tui_render_gen.wrapping_add(1).max(1);
        self.plugin_tui_frame_id = self.plugin_tui_frame_id.wrapping_add(1);
        let header = RenderHeader {
            host_id: self.session.host_id.clone(),
            server_epoch: self.session.server_epoch.clone(),
            client_id: self.active.route.client_id.to_string(),
            view_revision: self.active.route.view_revision,
            render_generation: self.plugin_tui_render_gen,
            frame_id: self.plugin_tui_frame_id,
            base_frame_id: None,
            ansi_bytes: ansi.len() as u32,
            preview: None,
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
            wrapped_rows: Vec::new(),
            tui_overlay_active: None,
        };
        timeout(
            COMMAND_TIMEOUT,
            crate::runtime::platform::render(self.writer, RenderFrame { header, ansi }),
        )
        .await??;
        Ok(())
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
