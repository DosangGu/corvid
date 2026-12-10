use std::ffi::OsString;
use std::fmt::Write as _;
use std::future::pending;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use compio::runtime::{JoinHandle, spawn};
use compio::time::{sleep_until, timeout};
use corvid_async::mpsc;
use corvid_core::Viewport;
use corvid_protocol::controller::{PAIR_CAPABILITY, PAIRING_SECONDS};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentProvider, AgentRestoreMode, Attach, AttachRole, ClaimWorkspaceWriter, Detach, Envelope,
    FrameApplied, InputChunk, LaunchCommand, MoveTab, PairingCode, PaneRestoreResult,
    PaneRestoreStatus, PasteBegin, PasteChunk, PasteEnd, RedrawView, ResizeViewport,
    RestoreWorkspace, RouteToken, ViewChanged, ViewSelection, Viewport as WireViewport,
};
use corvid_protocol::{
    ADAPTIVE_VIEWPORT_CAPABILITY, CLAIM_WORKSPACE_CAPABILITY, CLIPBOARD_WRITE_CAPABILITY,
    CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY, COMMAND_TIMEOUT, CREATE_VIEW_CAPABILITY,
    DEFAULT_SHELL_CAPABILITY, Frame, FrameError, MOVE_TAB_CAPABILITY, PANE_WRITERS_CAPABILITY,
    PeerRole, ProtocolFault, RESPONSE_NOTIFICATION_CAPABILITY, RenderFrame, STATUS_BAR_CAPABILITY,
    Session, decode_envelope,
};
use corvid_protocol::{CompioFrameReader as FrameReader, CompioFrameWriter as FrameWriter};
use uuid::Uuid;

use crate::compio_connection::{
    LocalConnection as Connection, LocalStream as LocalRead, LocalStream as LocalWrite,
};
use crate::connection::SocketRole;
use crate::keys::{Decoder, Input};
use crate::tty::Tty;
use crate::view_state::{self, Recorder, Target};
use crate::{AttachRecovery, ControlEndpoint};

const INPUT_CHUNK: usize = 8192;
const RESIZE_INTERVAL: Duration = Duration::from_millis(50);
const LEGACY_MAX_COLS: u16 = 300;
const LEGACY_MAX_ROWS: u16 = 120;

#[derive(Clone)]
pub struct AttachOptions {
    /// Persist TUI navigation separately from Desktop. Explicit tab or pane selection takes precedence.
    pub remember_view: bool,
    pub launch: Option<Vec<OsString>>,
    pub take_over: bool,
    /// Open a shell only when there is no live terminal to join.
    pub launch_if_empty: bool,
    pub agent: Option<AgentProvider>,
    pub escape_delay: Duration,
    pub restore_cwd: bool,
    pub workspace: Option<String>,
    pub tab: Option<String>,
    pub pane: Option<String>,
    pub new_workspace: Option<String>,
    pub workspace_directory: Option<String>,
    pub new_tab: Option<String>,
    pub claim_workspaces: Vec<Uuid>,
    /// The tab ID and its destination workspace ID.
    pub move_tab: Option<(Uuid, Uuid)>,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            remember_view: false,
            launch: None,
            take_over: false,
            launch_if_empty: false,
            agent: None,
            escape_delay: Duration::from_millis(100),
            restore_cwd: false,
            workspace: None,
            tab: None,
            pane: None,
            new_workspace: None,
            workspace_directory: None,
            new_tab: None,
            claim_workspaces: Vec::new(),
            move_tab: None,
        }
    }
}

pub fn check_tty() -> Result<()> {
    Tty::check().map(|_| ())
}

pub async fn attach(runtime: &Path, options: AttachOptions) -> Result<u32> {
    run_compio({
        let runtime = runtime.to_owned();
        move || async move { attach_terminal(&runtime, options).await }
    })
    .await
}

async fn run_compio<T, F, Run>(run: Run) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>>,
    Run: FnOnce() -> F + Send + 'static,
{
    let (_stop_on_drop, stopped) = corvid_async::oneshot::channel::<()>();
    let (finished, result) = corvid_async::oneshot::channel();
    std::thread::Builder::new()
        .name("corvid-tui".into())
        .spawn(move || {
            let outcome = compio::runtime::Runtime::new()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| {
                    runtime.block_on(async move {
                        // A cancelled caller releases the socket and restores terminal mode.
                        corvid_async::select! {
                            result = run() => result,
                            _ = stopped => bail!("Compio TUI was cancelled"),
                        }
                    })
                });
            let _ = finished.send(outcome);
        })?;
    result.await.context("Compio TUI worker stopped")?
}

async fn attach_terminal(runtime: &Path, mut options: AttachOptions) -> Result<u32> {
    Tty::check()?;
    let (viewport, mut cell_width_px, mut cell_height_px) = Tty::viewport_with_cell_size()?;
    let mut required = vec!["attach.v1".into(), "render.v1".into(), "paste.v1".into()];
    if options.workspace_directory.is_some() {
        required.push(corvid_protocol::WORKSPACE_DIRECTORY_CAPABILITY.into());
    }
    if options.take_over {
        ensure!(
            options.launch.is_none()
                && !options.launch_if_empty
                && options.new_workspace.is_none()
                && options.new_tab.is_none()
                && options.claim_workspaces.is_empty()
                && options.move_tab.is_none(),
            "pane takeover requires an existing terminal"
        );
        required.push(corvid_protocol::SESSION_CLIENTS_CAPABILITY.into());
        required.push(PANE_WRITERS_CAPABILITY.into());
    }
    if options.agent.is_some() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        required.push("agent_launch.v1".into());
        #[cfg(windows)]
        required.push(corvid_protocol::PROCESS_AGENT_LAUNCH_CAPABILITY.into());
    }
    let store = options.remember_view.then(view_state::tui_store).flatten();
    let saved_target = view_state::tui_target(runtime)?;
    let offer_recovery = can_restore(&options);
    let restore = offer_recovery
        .then(|| {
            store
                .as_ref()
                .and_then(|store| store.for_target(&saved_target))
        })
        .flatten();
    let recorder = store.as_ref().and_then(|store| match store.recorder() {
        Ok(recorder) => Some(recorder),
        Err(error) => {
            eprintln!("corvid: could not save TUI views: {error:#}");
            None
        }
    });
    let claims = std::mem::take(&mut options.claim_workspaces);
    let move_tab = options.move_tab;
    let pane_writer = claims.is_empty() && move_tab.is_none();
    if !claims.is_empty() {
        required.push(CLAIM_WORKSPACE_CAPABILITY.into());
    }
    if move_tab.is_some() {
        required.push(MOVE_TAB_CAPABILITY.into());
    }
    if options.pane.is_some() || restore.is_some() {
        required.push(CREATE_VIEW_CAPABILITY.into());
    }
    let connection = connect(runtime, required.clone()).await?;
    if let Some(saved) = restore {
        ensure!(
            connection.session.host_id == saved.host_id.to_string(),
            ProtocolFault::new(
                "HostMismatch",
                "the saved TUI connection points to a different host"
            )
        );
        let snapshot = crate::ControlEndpoint::Local(runtime.to_owned())
            .view_snapshot(
                &connection.session.host_id,
                &connection.session.server_epoch,
            )
            .await?;
        let view = saved.resolve(&snapshot).context(
            "Cannot restore the TUI view; use corvid attach --workspace ID --tab ID --pane ID to select a view"
        )?;
        options.workspace = Some(view.workspace_id);
        options.tab = Some(view.tab_id);
        options.pane = Some(view.pane_id);
        options.launch_if_empty = false;
    }
    let escape_delay = options.escape_delay;
    let scope = connection.session.clone();
    let mut preferred = None;
    let mut initial = options.clone();
    if can_use_saved_focus(&options)
        && scope
            .capabilities
            .iter()
            .any(|cap| cap == CREATE_VIEW_CAPABILITY)
        && let Some(workspace) = &options.workspace
        && let Some(saved) = store
            .as_ref()
            .and_then(|store| store.for_workspace(&saved_target, &scope.host_id, workspace))
        && let Ok(snapshot) = ControlEndpoint::Local(runtime.to_owned())
            .view_snapshot(&scope.host_id, &scope.server_epoch)
            .await
        && let Some(view) = saved.preferred_live_pane(&snapshot)
    {
        initial.tab = Some(view.tab_id.clone());
        initial.pane = Some(view.pane_id.clone());
        preferred = Some(view);
    }
    let probe = crate::tty_colors::probe_tty().await;
    if (cell_width_px == 0 || cell_height_px == 0)
        && let Some((w, h)) = probe.cell_size_px
    {
        cell_width_px = w;
        cell_height_px = h;
    }
    let cell_size = (cell_width_px, cell_height_px);
    let mut attached = timeout(
        COMMAND_TIMEOUT,
        request_attach(
            connection,
            viewport,
            cell_size,
            &probe,
            initial,
            pane_writer,
            offer_recovery,
            true,
        ),
    )
    .await?;
    if let Some(view) = preferred.as_ref() {
        match &attached {
            Ok((_, _, selection)) => ensure!(
                selection.as_ref() == Some(view),
                "daemon attached to a different pane than requested"
            ),
            Err(error) if view_state::workspace_preference_missed(error) => {
                let connection = connect(runtime, required.clone()).await?;
                check_recovery_scope(&scope, &connection.session)?;
                attached = timeout(
                    COMMAND_TIMEOUT,
                    request_attach(
                        connection,
                        viewport,
                        cell_size,
                        &probe,
                        options.clone(),
                        pane_writer,
                        false,
                        true,
                    ),
                )
                .await?;
            }
            Err(_) => {}
        }
    }
    let (connection, route, selection) = match attached {
        Ok(attached) => attached,
        Err(error) => {
            let mut offer = error.downcast::<AttachRecovery>()?;
            let mut expected_terminal = None;
            if offer.should_resume() {
                eprintln!("Restoring saved agent conversation…");
                offer.pane = restore_pane(runtime, &scope, &offer.view).await?;
                if matches!(
                    offer.pane.status(),
                    PaneRestoreStatus::Resumed | PaneRestoreStatus::Existing
                ) {
                    expected_terminal = Some(
                        offer
                            .pane
                            .terminal_id
                            .take()
                            .context("missing recovered terminal")?,
                    );
                }
            }
            if expected_terminal.is_none() && !confirm_recovery_shell(&offer).await? {
                return Ok(0);
            }
            let view = offer.view;
            options.workspace = Some(view.workspace_id.clone());
            options.tab = Some(view.tab_id.clone());
            options.pane = Some(view.pane_id.clone());
            options.launch_if_empty = false;
            options.launch = expected_terminal.is_none().then(Vec::new);
            let connection = connect(runtime, required).await?;
            check_recovery_scope(&scope, &connection.session)?;
            let attached = timeout(
                COMMAND_TIMEOUT,
                request_attach(
                    connection,
                    viewport,
                    cell_size,
                    &probe,
                    options,
                    pane_writer,
                    false,
                    false,
                ),
            )
            .await??;
            ensure!(
                attached.2.as_ref() == Some(&view)
                    && expected_terminal
                        .as_ref()
                        .is_none_or(|id| attached.1.terminal_id == *id),
                ProtocolFault::new("TargetGone", "the recovery pane changed before attach")
            );
            attached
        }
    };
    let notification = ResponseNotification::negotiate(&connection.session);
    let initial_pane = selection
        .as_ref()
        .map(|s| s.pane_id.clone())
        .unwrap_or_default();
    if let (Some(recorder), Some(selection)) = (&recorder, selection) {
        recorder.record(
            saved_target.clone(),
            &connection.session.host_id,
            &selection,
        );
    }
    let kitty_graphics_enabled = probe.kitty_graphics
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_GRAPHICS_CAPABILITY);
    let kitty_dnd_enabled = probe.kitty_graphics
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_DND_CAPABILITY);
    let shutdown = attach_shutdown()?;
    corvid_async::select! {
        // Register signals before entering raw mode. A signal can interrupt a
        // partial write, so drop the connection to fence the route on EOF.
        biased;
        result = shutdown => result.map(|()| 0),
        result = async {
            let mouse = workspace_ui(&connection, pane_writer);
            let tty = Tty::enter(mouse)?;
            if kitty_graphics_enabled {
                tty.enable_kitty_graphics();
            }
            if kitty_dnd_enabled {
                tty.enable_kitty_dnd();
            }
            tty.set_alternate_screen_active(true);
            timeout(COMMAND_TIMEOUT, tty.write_all(b"\x1b[?1049h\x1b[?2004h")).await??;
            let mut client = Interactive::new(
                connection,
                viewport,
                route,
                escape_delay,
                notification,
                kitty_graphics_enabled,
                kitty_dnd_enabled,
                probe.kitty_keyboard,
                initial_pane,
                cell_size,
            );
            client.saved_view = recorder.map(|recorder| (recorder, saved_target));
            client.configure_layout(&tty, claims, move_tab).await?;
            client.run(&tty).await
        } => result,
    }
}

fn attach_shutdown() -> Result<impl Future<Output = Result<()>>> {
    Ok(async {
        #[cfg(unix)]
        {
            use compio::signal::unix::signal;
            use nix::libc::{SIGHUP, SIGTERM};
            corvid_async::select! {
                result = signal(SIGTERM) => result?,
                result = signal(SIGHUP) => result?,
                result = compio::signal::ctrl_c() => result?,
            }
        }
        #[cfg(windows)]
        compio::signal::windows::ctrl_break().await?;
        Ok(())
    })
}

fn workspace_ui(connection: &Connection, pane_writer: bool) -> bool {
    pane_writer
        && std::env::var_os("CORVID_LEGACY_TUI").is_none_or(|value| value != "1")
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::WORKSPACE_UI_CAPABILITY)
}

async fn connect(runtime: &Path, required: Vec<String>) -> Result<Connection> {
    {
        let stream = crate::compio_connection::open(runtime, SocketRole::Client)
            .await
            .context("DaemonUnavailable")?;
        timeout(
            COMMAND_TIMEOUT,
            Connection::establish(stream, PeerRole::Tui, required, None),
        )
        .await
        .context("daemon handshake timed out")?
    }
}

fn can_restore(options: &AttachOptions) -> bool {
    options.workspace.is_none() && !options.take_over && can_use_saved_focus(options)
}

fn can_use_saved_focus(options: &AttachOptions) -> bool {
    options.remember_view
        && options.tab.is_none()
        && options.pane.is_none()
        && options.launch.is_none()
        && options.agent.is_none()
        && !options.restore_cwd
        && options.new_workspace.is_none()
        && options.workspace_directory.is_none()
        && options.new_tab.is_none()
        && options.claim_workspaces.is_empty()
        && options.move_tab.is_none()
}

async fn confirm_recovery_shell(offer: &AttachRecovery) -> Result<bool> {
    let tty = Tty::enter(false)?;
    let reason = offer.pane.error.as_ref().map_or_else(
        || "Could not restore the saved agent conversation.".to_owned(),
        |error| corvid_protocol::sanitize_fault_message(&error.message),
    );
    tty.write_all(format!("{reason}\r\n[S] Open shell  [Esc] Cancel\r\n").as_bytes())
        .await?;
    let mut key = [0];
    loop {
        if tty.read(&mut key).await? == 0 {
            return Ok(false);
        }
        match key[0].to_ascii_lowercase() {
            b's' => return Ok(true),
            3 | 4 | 27 => return Ok(false),
            _ => {}
        }
    }
}

fn check_recovery_scope(original: &Session, current: &Session) -> Result<()> {
    ensure!(
        original.host_id == current.host_id && original.server_epoch == current.server_epoch,
        ProtocolFault::new("TargetGone", "the daemon changed while recovering the pane")
    );
    Ok(())
}

async fn restore_pane(
    runtime: &Path,
    scope: &Session,
    view: &ViewSelection,
) -> Result<PaneRestoreResult> {
    let mut link = ControlEndpoint::Local(runtime.to_owned())
        .interactive(vec![corvid_protocol::RESTORE_AGENTS_CAPABILITY.into()])
        .await?;
    check_recovery_scope(scope, link.session())?;
    let result = link
        .restore_workspace(RestoreWorkspace {
            workspace_id: view.workspace_id.clone(),
            pane_id: Some(view.pane_id.clone()),
            mode: AgentRestoreMode::Resume as i32,
        })
        .await?;
    let pane = result
        .panes
        .into_iter()
        .next()
        .context("missing recovered pane")?;
    ensure!(
        pane.location.as_ref() == Some(view),
        "the restore result targeted a different pane"
    );
    Ok(pane)
}

#[allow(clippy::too_many_arguments)]
async fn request_attach(
    mut connection: Connection,
    viewport: Viewport,
    cell_size: (u32, u32),
    probe: &crate::tty_colors::TtyProbe,
    options: AttachOptions,
    pane_writer: bool,
    offer_recovery: bool,
    implicit_takeover: bool,
) -> Result<(
    Connection,
    RouteToken,
    Option<corvid_protocol::wire::ViewSelection>,
)> {
    check_viewport_support(&connection.session, viewport)?;
    let mut terminal_capabilities = vec!["legacy_vt.v1".into(), "tabs.v1".into()];
    for capability in [
        PAIR_CAPABILITY,
        STATUS_BAR_CAPABILITY,
        corvid_protocol::VIEW_TITLES_CAPABILITY,
        CLOSE_VIEW_CAPABILITY,
        corvid_protocol::SESSION_CLIENTS_CAPABILITY,
    ] {
        if connection
            .session
            .capabilities
            .iter()
            .any(|name| name == capability)
        {
            terminal_capabilities.push(capability.into());
        }
    }
    if workspace_ui(&connection, pane_writer) {
        terminal_capabilities.push(corvid_protocol::WORKSPACE_UI_CAPABILITY.into());
    }
    if pane_writer
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == PANE_WRITERS_CAPABILITY)
    {
        terminal_capabilities.push(PANE_WRITERS_CAPABILITY.into());
    }
    if clipboard_write_enabled(&connection.session) {
        terminal_capabilities.push(CLIPBOARD_WRITE_CAPABILITY.into());
    }
    if connection
        .session
        .capabilities
        .iter()
        .any(|name| name == COMMAND_HISTORY_CAPABILITY)
    {
        terminal_capabilities.push(COMMAND_HISTORY_CAPABILITY.into());
    }
    if ResponseNotification::negotiate(&connection.session).is_some() {
        terminal_capabilities.push(RESPONSE_NOTIFICATION_CAPABILITY.into());
        if connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY)
        {
            terminal_capabilities.push(corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY.into());
        }
    }
    if connection
        .session
        .capabilities
        .iter()
        .any(|name| name == CREATE_VIEW_CAPABILITY)
    {
        terminal_capabilities.push(CREATE_VIEW_CAPABILITY.into());
    }
    if probe.kitty_graphics
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_GRAPHICS_CAPABILITY)
    {
        terminal_capabilities.push(corvid_protocol::KITTY_GRAPHICS_CAPABILITY.into());
    }
    if probe.kitty_graphics
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_DND_CAPABILITY)
    {
        terminal_capabilities.push(corvid_protocol::KITTY_DND_CAPABILITY.into());
    }
    let launch_if_empty = options.launch_if_empty
        && connection
            .session
            .capabilities
            .iter()
            .any(|name| name == DEFAULT_SHELL_CAPABILITY);
    if launch_if_empty {
        terminal_capabilities.push(DEFAULT_SHELL_CAPABILITY.into());
    }
    let can_resume = pane_writer
        && options.new_workspace.is_none()
        && options.new_tab.is_none()
        && (options.launch.is_none() || launch_if_empty)
        && [
            PANE_WRITERS_CAPABILITY,
            corvid_protocol::SESSION_CLIENTS_CAPABILITY,
            corvid_protocol::RESUME_ATTACH_CAPABILITY,
        ]
        .iter()
        .all(|capability| {
            connection
                .session
                .capabilities
                .iter()
                .any(|name| name == capability)
        });
    let take_over = options.take_over || (implicit_takeover && can_resume);
    let workspace_directory_supported = connection
        .session
        .capabilities
        .iter()
        .any(|name| name == corvid_protocol::WORKSPACE_DIRECTORY_CAPABILITY);
    let launch = options
        .launch
        .or_else(|| launch_if_empty.then(Vec::new))
        .map(|argv| -> Result<LaunchCommand> {
            Ok(LaunchCommand {
                argv: argv.into_iter().map(OsString::into_encoded_bytes).collect(),
                agent_provider: options.agent.map(|provider| provider as i32),
                agent_provider_id: None,
                cwd: if options.restore_cwd || workspace_directory_supported {
                    None
                } else if launch_if_empty {
                    std::env::current_dir()
                        .ok()
                        .map(|path| path.as_os_str().as_encoded_bytes().to_vec())
                } else {
                    Some(
                        std::env::current_dir()?
                            .as_os_str()
                            .as_encoded_bytes()
                            .to_vec(),
                    )
                },
            })
        })
        .transpose()?;
    let fallback_directory = if workspace_directory_supported
        && !options.restore_cwd
        && launch.is_some()
        && options.workspace_directory.is_none()
    {
        let cwd = if launch_if_empty {
            std::env::current_dir().ok()
        } else {
            Some(std::env::current_dir()?)
        };
        cwd.map(|path| path.into_os_string().into_encoded_bytes())
    } else {
        None
    };
    let terminal_colors = probe.colors.clone();
    let mut attach = Attach {
        writer_resume_token: None,
        agent_run_id: None,
        workspace_id: options.workspace,
        tab_id: options.tab,
        pane_id: options.pane,
        create_workspace: options.new_workspace,
        workspace_directory: options.workspace_directory,
        fallback_directory,
        create_tab: options.new_tab,
        take_over,
        expected_terminal_id: None,
        viewport: Some(wire_viewport(viewport, cell_size.0, cell_size.1)),
        terminal_capabilities,
        requested_role: AttachRole::Writer as i32,
        launch,
        terminal_colors,
    };
    let recovery_requested =
        offer_recovery && AttachRecovery::request(&connection.session, &mut attach);
    let request = connection.session.envelope(
        Some(Uuid::new_v4().to_string()),
        Body::Attach(attach.clone()),
    );
    connection.writer.envelope(&request).await?;
    let reply = connection
        .reader
        .next_envelope()
        .await?
        .context("daemon closed during attach")?;
    connection.session.validate_scope(&reply)?;
    ensure!(
        reply.request_id == request.request_id,
        "Attach response ID mismatch"
    );

    let attached = match reply.body {
        Some(Body::Attached(attached)) => attached,
        Some(Body::WorkspaceRestored(reply)) if recovery_requested => {
            return Err(AttachRecovery::from_reply(&attach, reply)?.into());
        }
        Some(Body::Error(error)) => return Err(ProtocolFault::from_wire(&error).into()),
        _ => bail!("unexpected Attach response"),
    };
    let route = attached
        .route_token
        .context("attached client has no input route")?;
    ensure!(
        route.client_id == attached.client_id
            && route.connection_generation == attached.connection_generation
            && route.connection_generation > 0
            && route.view_revision > 0
            && route.writer_lease_generation > 0
            && Uuid::parse_str(&route.client_id).is_ok()
            && Uuid::parse_str(&route.terminal_id).is_ok(),
        "invalid initial input route"
    );
    Ok((connection, route, attached.selection))
}

struct Incoming {
    frames: mpsc::Receiver<Result<Frame, corvid_protocol::FrameError>>,
    _task: JoinHandle<()>,
}

impl Incoming {
    fn start(mut reader: FrameReader<LocalRead>) -> Self {
        let (sender, frames) = mpsc::channel(1);
        let task = spawn(async move {
            loop {
                let item = match reader.next_frame().await {
                    Ok(Some(frame)) => Ok(frame),
                    Ok(None) => return,
                    Err(error) => {
                        let _ = sender.send(Err(error)).await;
                        return;
                    }
                };
                if sender.send(item).await.is_err() {
                    return;
                }
            }
        });
        Self {
            frames,
            _task: task,
        }
    }
}

struct Interactive {
    saved_view: Option<(Recorder, Target)>,
    session: Session,
    writer: FrameWriter<LocalWrite>,
    incoming: Incoming,
    route: RouteToken,
    viewport: Viewport,
    pending_resize: Option<PendingResize>,
    keys: Decoder,
    input_sequence: u64,
    request_sequence: u64,
    applied: Option<(u64, u64)>,
    pairing: Option<PairingDisplay>,
    restoring: bool,
    notification: Option<ResponseNotification>,
    clipboard_write: bool,
    command_history: bool,
    kitty_graphics: Option<crate::kitty_graphics::TuiKittyGraphics>,
    kitty_dnd: Option<crate::kitty_dnd::TuiKittyDnd>,
    terminal_modes: TuiTerminalModes,
    current_pane: String,
    fallback_cell_size: (u32, u32),
}

#[derive(Default)]
struct TuiTerminalModes {
    kitty_keyboard_supported: bool,
    kitty_keyboard_flags: u32,
    focus_events: bool,
    pointer_shape: Option<corvid_protocol::wire::PointerShape>,
}

impl TuiTerminalModes {
    fn new(kitty_keyboard_supported: bool) -> Self {
        Self {
            kitty_keyboard_supported,
            ..Self::default()
        }
    }

    fn sync(&mut self, header: &corvid_protocol::wire::RenderHeader) -> Vec<u8> {
        let mut out = Vec::new();
        if self.kitty_keyboard_supported {
            let flags = header.kitty_keyboard_flags.unwrap_or(0);
            if flags != self.kitty_keyboard_flags {
                self.kitty_keyboard_flags = flags;
                let _ = std::io::Write::write_fmt(&mut out, format_args!("\x1b[={flags};1u"));
            }
        }
        let focus = header.focus_events.unwrap_or(false);
        if focus != self.focus_events {
            self.focus_events = focus;
            out.extend_from_slice(if focus {
                b"\x1b[?1004h"
            } else {
                b"\x1b[?1004l"
            });
        }
        let shape = header
            .pointer_shape
            .map(|_| header.pointer_shape())
            .filter(|s| *s != corvid_protocol::wire::PointerShape::Unspecified);
        if shape != self.pointer_shape {
            self.pointer_shape = shape;
            if let Some(name) = shape.and_then(pointer_shape_css_name) {
                let _ = std::io::Write::write_fmt(&mut out, format_args!("\x1b]22;{name}\x1b\\"));
            } else {
                out.extend_from_slice(b"\x1b]22;\x1b\\");
            }
        }
        out
    }

    fn clear(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.kitty_keyboard_flags != 0 {
            self.kitty_keyboard_flags = 0;
            out.extend_from_slice(b"\x1b[=0;1u");
        }
        if self.focus_events {
            self.focus_events = false;
            out.extend_from_slice(b"\x1b[?1004l");
        }
        if self.pointer_shape.take().is_some() {
            out.extend_from_slice(b"\x1b]22;\x1b\\");
        }
        out
    }
}

fn pointer_shape_css_name(shape: corvid_protocol::wire::PointerShape) -> Option<&'static str> {
    use corvid_protocol::wire::PointerShape;
    match shape {
        PointerShape::Unspecified => None,
        PointerShape::Default => Some("default"),
        PointerShape::Text => Some("text"),
        PointerShape::Pointer => Some("pointer"),
        PointerShape::Move => Some("move"),
        PointerShape::Grab => Some("grab"),
        PointerShape::Grabbing => Some("grabbing"),
        PointerShape::EwResize => Some("ew-resize"),
        PointerShape::NsResize => Some("ns-resize"),
        PointerShape::NotAllowed => Some("not-allowed"),
        PointerShape::Wait => Some("wait"),
        PointerShape::Crosshair => Some("crosshair"),
    }
}

fn clipboard_write_enabled(session: &Session) -> bool {
    std::env::var_os("CORVID_ALLOW_CLIPBOARD_WRITE").is_none_or(|value| value != "0")
        && session
            .capabilities
            .iter()
            .any(|cap| cap == CLIPBOARD_WRITE_CAPABILITY)
}

#[derive(Clone, Copy)]
enum ResponseNotification {
    Bell,
    Osc9,
}

impl ResponseNotification {
    fn negotiate(session: &Session) -> Option<Self> {
        if !session
            .capabilities
            .iter()
            .any(|name| name == RESPONSE_NOTIFICATION_CAPABILITY)
        {
            return None;
        }
        match std::env::var("CORVID_NOTIFY").as_deref() {
            Ok("osc9") => Some(Self::Osc9),
            Ok("bell") => Some(Self::Bell),
            Err(std::env::VarError::NotPresent) if std::env::var_os("SSH_TTY").is_some() => {
                Some(Self::Bell)
            }
            _ => None,
        }
    }

    fn signal(self, provider: i32) -> Option<&'static [u8]> {
        let provider = AgentProvider::try_from(provider).ok()?;
        match (self, provider) {
            (
                Self::Bell,
                AgentProvider::Claude
                | AgentProvider::Codex
                | AgentProvider::Antigravity
                | AgentProvider::Terminal,
            ) => Some(b"\x07"),
            (Self::Osc9, AgentProvider::Claude) => {
                Some(b"\x1b]9;Corvid: Claude response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Codex) => {
                Some(b"\x1b]9;Corvid: Codex response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Antigravity) => {
                Some(b"\x1b]9;Corvid: Antigravity response observed\x1b\\")
            }
            (Self::Osc9, AgentProvider::Terminal) => {
                Some(b"\x1b]9;Corvid: Terminal response observed\x1b\\")
            }
            (_, AgentProvider::Unspecified) => None,
        }
    }
}

fn format_tty_notification(notification: &corvid_protocol::wire::TerminalNotification) -> String {
    let raw = match (
        notification.title.trim().is_empty(),
        notification.body.trim().is_empty(),
    ) {
        (false, false) => format!(
            "{} - {}",
            notification.title.trim(),
            notification.body.trim().replace('\n', " ")
        ),
        (false, true) => notification.title.trim().to_string(),
        (true, false) => notification.body.trim().replace('\n', " "),
        (true, true) => String::new(),
    };
    raw.chars()
        .filter(|ch| !corvid_core::layout::is_unsafe_display_char(*ch))
        .take(200)
        .collect()
}

struct PendingResize {
    viewport: Viewport,
    request_id: String,
    deadline: Instant,
}

struct PairingDisplay {
    code: Uuid,
    deadline: Instant,
}

impl Interactive {
    #[allow(clippy::too_many_arguments)]
    fn new(
        connection: Connection,
        viewport: Viewport,
        route: RouteToken,
        escape_delay: Duration,
        notification: Option<ResponseNotification>,
        kitty_graphics: bool,
        kitty_dnd: bool,
        kitty_keyboard: bool,
        current_pane: String,
        fallback_cell_size: (u32, u32),
    ) -> Self {
        let clipboard_write = clipboard_write_enabled(&connection.session);
        let command_history = connection
            .session
            .capabilities
            .iter()
            .any(|cap| cap == COMMAND_HISTORY_CAPABILITY);
        Self {
            saved_view: None,
            session: connection.session,
            writer: connection.writer,
            incoming: Incoming::start(connection.reader),
            route,
            viewport,
            pending_resize: None,
            keys: Decoder::new(escape_delay),
            input_sequence: 0,
            request_sequence: 0,
            applied: None,
            pairing: None,
            restoring: false,
            notification,
            clipboard_write,
            command_history,
            kitty_graphics: kitty_graphics.then(|| {
                let mut kg = crate::kitty_graphics::TuiKittyGraphics::default();
                kg.set_cell_size(fallback_cell_size.0, fallback_cell_size.1);
                kg
            }),
            kitty_dnd: kitty_dnd.then(crate::kitty_dnd::TuiKittyDnd::default),
            terminal_modes: TuiTerminalModes::new(kitty_keyboard),
            current_pane,
            fallback_cell_size,
        }
    }

    async fn configure_layout(
        &mut self,
        tty: &Tty,
        claims: Vec<Uuid>,
        move_tab: Option<(Uuid, Uuid)>,
    ) -> Result<()> {
        for workspace in claims {
            let workspace_id = workspace.to_string();
            let request = Body::ClaimWorkspaceWriter(ClaimWorkspaceWriter {
                workspace_id: workspace_id.clone(),
            });
            let reply = self.layout_request(tty, request).await?;
            ensure!(
                matches!(reply, Body::WriterClaimed(claim) if claim.workspace_id == workspace_id && claim.generation > 0),
                "unexpected workspace claim reply"
            );
        }

        if let Some((tab, destination)) = move_tab {
            let tab_id = tab.to_string();
            let destination_workspace_id = destination.to_string();
            let request = Body::MoveTab(MoveTab {
                expected_view_revision: Some(self.route.view_revision),
                tab_id: tab_id.clone(),
                destination_workspace_id: destination_workspace_id.clone(),
            });
            let reply = self.layout_request(tty, request).await?;
            let Body::TabMoved(moved) = reply else {
                bail!("unexpected tab move reply");
            };
            ensure!(
                moved.commit_sequence > 0
                    && moved.location.is_some_and(|location| {
                        location.workspace_id == destination_workspace_id
                            && location.tab_id == tab_id
                    }),
                "tab move reply has an unexpected location"
            );
        }
        Ok(())
    }

    async fn layout_request(&mut self, tty: &Tty, request: Body) -> Result<Body> {
        let request_id = self.send(request).await?;
        timeout(COMMAND_TIMEOUT, async {
            loop {
                let frame = self
                    .incoming
                    .frames
                    .recv()
                    .await
                    .context("daemon closed during layout setup")??;
                match frame {
                    Frame::Render(render) => {
                        let applied = self.render(tty, render).await?;
                        self.send(Body::FrameApplied(applied)).await?;
                    }
                    Frame::Structured(payload) => {
                        let envelope = self.scoped_envelope(&payload)?;
                        if envelope.request_id.as_deref() == Some(&request_id) {
                            return match envelope.body.context("missing layout response")? {
                                Body::Error(error) => Err(ProtocolFault::from_wire(&error).into()),
                                body => Ok(body),
                            };
                        }
                        ensure!(
                            self.event(tty, envelope).await?.is_none(),
                            "terminal closed during layout setup"
                        );
                    }
                }
            }
        })
        .await
        .context("layout request timed out")?
    }

    async fn run(&mut self, tty: &Tty) -> Result<u32> {
        let mut buffer = [0; INPUT_CHUNK];
        let mut next_resize = Instant::now();
        loop {
            let input_deadline = self.keys.deadline();
            let pairing_deadline = self.pairing.as_ref().map(|pairing| pairing.deadline);
            let resized = async {
                {
                    sleep_until(next_resize).await;
                    let now = Instant::now();
                    let offset = now.saturating_duration_since(next_resize).as_nanos()
                        % RESIZE_INTERVAL.as_nanos();
                    next_resize = now + RESIZE_INTERVAL - Duration::from_nanos(offset as u64);
                }
            };
            corvid_async::select! {
                item = self.incoming.frames.recv() => {
                    let frame = item.context("daemon closed the attached connection")??;
                    if let Some(status) = self.receive(tty, frame).await? {
                        return Ok(status);
                    }
                }
                count = tty.read(&mut buffer) => {
                    let count = count?;
                    if count == 0 {
                        return self.detach().await;
                    }
                    if self.pairing.is_some() {
                        if buffer[..count].iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0x1b)) {
                            self.dismiss_pairing(tty).await?;
                        }
                        continue;
                    }
                    if self.restoring {
                        continue;
                    }
                    let events = self.keys.feed(&buffer[..count], self.pending_resize.is_none())?;
                    self.forward(tty, events).await?;
                }
                _ = resized => self.resize().await?,
                _ = wait_until(pairing_deadline) => self.dismiss_pairing(tty).await?,
                _ = wait_until(input_deadline) => {
                    let events = self.keys.expire()?;
                    self.forward(tty, events).await?;
                }
            }
        }
    }

    async fn receive(&mut self, tty: &Tty, frame: Frame) -> Result<Option<u32>> {
        match frame {
            Frame::Render(render) => {
                let applied = self.render(tty, render).await?;
                self.acknowledge_frame(applied).await
            }
            Frame::Structured(payload) => {
                let envelope = self.scoped_envelope(&payload)?;
                self.event(tty, envelope).await
            }
        }
    }

    async fn acknowledge_frame(&mut self, applied: FrameApplied) -> Result<Option<u32>> {
        let Err(error) = self.send(Body::FrameApplied(applied)).await else {
            return Ok(None);
        };

        if let Some(FrameError::Io(io)) = error.downcast_ref()
            && peer_disconnected(io)
            && let Some(status) = self.read_final_status().await?
        {
            return Ok(Some(status));
        }
        Err(error).context("acknowledging the terminal frame")
    }

    async fn read_final_status(&mut self) -> Result<Option<u32>> {
        // The daemon can queue the final event and close its end of the stream
        // before a render acknowledgement reaches it.
        timeout(COMMAND_TIMEOUT, async {
            while let Some(frame) = self.incoming.frames.recv().await {
                if let Frame::Structured(payload) = frame?
                    && let Some(status) = self.final_status(&self.scoped_envelope(&payload)?)?
                {
                    return Ok(Some(status));
                }
            }
            Ok(None)
        })
        .await
        .context("waiting for the daemon's final terminal status")?
    }

    fn final_status(&self, envelope: &Envelope) -> Result<Option<u32>> {
        match &envelope.body {
            Some(Body::TerminalExited(exited)) => {
                ensure!(
                    exited.terminal_id == self.route.terminal_id,
                    "unexpected terminal exit"
                );
                Ok(Some(exited.exit_code))
            }
            Some(Body::Detach(_)) => Ok(Some(0)),
            _ => Ok(None),
        }
    }

    fn scoped_envelope(&self, payload: &[u8]) -> Result<Envelope> {
        let envelope = decode_envelope(payload)?;
        self.session.validate_scope(&envelope)?;
        Ok(envelope)
    }

    async fn event(&mut self, tty: &Tty, envelope: Envelope) -> Result<Option<u32>> {
        match envelope.body {
            Some(Body::ViewChanged(view)) => {
                let paste_discarded = view.paste_discarded || self.keys.capturing_paste();
                let clear = self.view_changed(tty, view)?;
                if !clear.is_empty() {
                    timeout(COMMAND_TIMEOUT, tty.write_all(&clear)).await??;
                }
                if self.pairing.is_some() {
                    self.paint_pairing(tty).await?;
                }
                if paste_discarded {
                    timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                }
            }
            Some(Body::ClipboardWrite(clipboard)) => {
                if (self.clipboard_write || (clipboard.user_initiated && self.command_history))
                    && clipboard.route_token.as_ref() == Some(&self.route)
                    && self.pending_resize.is_none()
                    && corvid_protocol::valid_clipboard_text(&clipboard.text)
                {
                    let encoded = STANDARD.encode(clipboard.text);
                    let osc = format!("\x1b]52;c;{encoded}\x1b\\");
                    timeout(COMMAND_TIMEOUT, tty.write_all(osc.as_bytes())).await??;
                }
            }
            Some(Body::PairingCode(code)) => self.show_pairing(tty, code).await?,
            Some(Body::AgentResponded(response)) => {
                if let Some(bytes) = self
                    .notification
                    .and_then(|notification| notification.signal(response.provider))
                {
                    timeout(COMMAND_TIMEOUT, tty.write_all(bytes)).await??;
                }
            }
            Some(Body::TerminalNotification(notification)) => {
                if notification.route_token.as_ref() == Some(&self.route)
                    && self.pending_resize.is_none()
                    && corvid_protocol::valid_terminal_notification(&notification)
                    && notification.action()
                        == corvid_protocol::wire::TerminalNotificationAction::Show
                    && let Some(kind) = self.notification
                {
                    match kind {
                        ResponseNotification::Bell => {
                            timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                        }
                        ResponseNotification::Osc9 => {
                            let summary = format_tty_notification(&notification);
                            if !summary.is_empty() {
                                let osc = format!("\x1b]9;{summary}\x1b\\");
                                timeout(COMMAND_TIMEOUT, tty.write_all(osc.as_bytes())).await??;
                            }
                        }
                    }
                }
            }
            Some(Body::TerminalImage(image)) => {
                if let Some(kg) = &mut self.kitty_graphics
                    && let Some(bytes) = kg.ingest_image(image)
                    && self.pairing.is_none()
                    && !self.restoring
                {
                    timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
                }
            }
            Some(Body::TerminalDndRequest(request)) => {
                if let Some(dnd) = &self.kitty_dnd
                    && self.pairing.is_none()
                    && !self.restoring
                {
                    let bytes = dnd.relay_request(&request);
                    timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
                }
            }
            Some(Body::Error(error)) if error.code == "InputBusy" => {
                if self.pending_resize.as_ref().is_some_and(|resize| {
                    envelope.request_id.as_deref() == Some(resize.request_id.as_str())
                }) {
                    self.pending_resize = None;
                } else {
                    timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                }
            }
            Some(Body::Error(error))
                if matches!(
                    error.code.as_str(),
                    "StaleRoute"
                        | "WorkspaceBusy"
                        | "WriterRequired"
                        | "TargetGone"
                        | "NoTerminal"
                        | "ObserverRequired"
                ) =>
            {
                timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
            }
            Some(Body::Error(error)) => return Err(ProtocolFault::from_wire(&error).into()),
            Some(Body::TerminalExited(_) | Body::Detach(_)) => {
                return self.final_status(&envelope);
            }
            Some(Body::WorkspaceClientsDisconnected(_)) => {}
            _ => bail!("unsupported daemon event"),
        }
        Ok(None)
    }

    async fn render(&mut self, tty: &Tty, render: RenderFrame) -> Result<FrameApplied> {
        let header = render.header;
        ensure!(
            header.host_id == self.session.host_id
                && header.server_epoch == self.session.server_epoch
                && header.client_id == self.route.client_id
                && header.view_revision == self.route.view_revision,
            "render frame targets a different connection or view"
        );
        match (self.applied, header.base_frame_id) {
            (None, None) => {}
            (Some((generation, frame_id)), Some(base)) => {
                ensure!(
                    generation == header.render_generation && frame_id == base,
                    "render base mismatch"
                );
            }
            (Some((generation, frame_id)), None) => {
                ensure!(
                    header.render_generation > generation && header.frame_id > frame_id,
                    "stale full render"
                );
            }
            _ => bail!("render stream requires a full redraw"),
        }

        if self.pairing.is_none() && (!self.restoring || header.base_frame_id.is_none()) {
            let framed = if let Some(kg) = &mut self.kitty_graphics {
                kg.render_frame(
                    &render.ansi,
                    &self.current_pane,
                    &header.image_placements,
                    header.base_frame_id.is_none(),
                )
            } else {
                wrap_synchronized_frame(&render.ansi)
            };
            timeout(COMMAND_TIMEOUT, tty.write_all(&framed)).await??;
            if let Some(dnd) = &mut self.kitty_dnd
                && let Some(bytes) = dnd.sync_accept_mimes(&header.dnd_accept_mimes)
            {
                timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
            }
            let mode_bytes = self.terminal_modes.sync(&header);
            tty.set_kitty_keyboard_active(self.terminal_modes.kitty_keyboard_flags != 0);
            tty.set_focus_events_active(self.terminal_modes.focus_events);
            tty.set_pointer_shape_active(self.terminal_modes.pointer_shape.is_some());
            if !mode_bytes.is_empty() {
                timeout(COMMAND_TIMEOUT, tty.write_all(&mode_bytes)).await??;
            }
            self.restoring = false;
        }
        self.applied = Some((header.render_generation, header.frame_id));
        Ok(FrameApplied {
            render_generation: header.render_generation,
            frame_id: header.frame_id,
        })
    }

    fn view_changed(&mut self, tty: &Tty, view: ViewChanged) -> Result<Vec<u8>> {
        let route = view.route_token.context("view update has no input route")?;
        ensure!(
            route.view_revision == view.view_revision,
            "inconsistent view revision"
        );
        if route == self.route {
            return Ok(Vec::new());
        }
        ensure!(
            route.client_id == self.route.client_id
                && route.connection_generation == self.route.connection_generation
                && route.writer_lease_generation > 0
                && Uuid::parse_str(&route.terminal_id).is_ok()
                && self.route.view_revision.checked_add(1) == Some(route.view_revision),
            "view update targets a different or retired route"
        );
        let pending = self.pending_resize.take();
        self.viewport = match view.viewport {
            Some(viewport) => {
                Viewport::new(u16::try_from(viewport.cols)?, u16::try_from(viewport.rows)?)?
            }
            None => pending.context("view update has no viewport")?.viewport,
        };
        self.drain_retired_input(tty)?;
        if let Some(selection) = &view.selection {
            self.current_pane.clone_from(&selection.pane_id);
        }
        let mut clear_bytes = Vec::new();
        if let Some(kg) = &mut self.kitty_graphics {
            clear_bytes.extend_from_slice(kg.clear_all());
        }
        if let Some(dnd) = &mut self.kitty_dnd {
            clear_bytes.extend_from_slice(dnd.clear());
        }
        clear_bytes.extend_from_slice(&self.terminal_modes.clear());
        tty.set_kitty_keyboard_active(false);
        tty.set_focus_events_active(false);
        tty.set_pointer_shape_active(false);
        if let (Some((recorder, target)), Some(selection)) = (&self.saved_view, &view.selection) {
            recorder.record(target.clone(), &self.session.host_id, selection);
        }
        self.route = route;
        self.applied = None;
        Ok(clear_bytes)
    }

    fn drain_retired_input(&mut self, tty: &Tty) -> Result<()> {
        self.keys.retire();
        let mut bytes = [0; INPUT_CHUNK];
        for _ in 0..8 {
            match tty.try_read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(count) => {
                    self.keys.feed(&bytes[..count], false)?;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("TTY input did not drain during route change")
    }

    async fn forward(&mut self, tty: &Tty, events: Vec<Input>) -> Result<()> {
        if self.pending_resize.is_some() || self.pairing.is_some() || self.restoring {
            return Ok(());
        }
        for event in events {
            match event {
                Input::Keys(data) => {
                    let sequence = self.next_input_sequence()?;
                    self.send(Body::InputChunk(InputChunk {
                        route_token: Some(self.route.clone()),
                        input_sequence: sequence,
                        data,
                    }))
                    .await?;
                }
                Input::Paste(bytes) => {
                    let sequence = self.next_input_sequence()?;
                    self.paste(sequence, &bytes).await?;
                }
                Input::OversizedPaste => {
                    let _ = tty.write_all(b"\x07").await;
                }
            }
        }
        Ok(())
    }

    async fn show_pairing(&mut self, tty: &Tty, code: PairingCode) -> Result<()> {
        ensure!(
            (1..=PAIRING_SECONDS).contains(&code.expires_in_seconds),
            "invalid pairing expiry"
        );
        let code_id = Uuid::parse_str(&code.code)?;
        ensure!(!code_id.is_nil(), "invalid pairing code");
        self.keys.retire();
        self.pairing = Some(PairingDisplay {
            code: code_id,
            deadline: Instant::now() + Duration::from_secs(u64::from(code.expires_in_seconds)),
        });
        self.paint_pairing(tty).await
    }

    async fn paint_pairing(&self, tty: &Tty) -> Result<()> {
        let pairing = self
            .pairing
            .as_ref()
            .context("pairing display is unavailable")?;
        let cols = usize::from(self.viewport.cols.get());
        let rows = usize::from(self.viewport.rows.get());
        let code = pairing.code.to_string();
        let text = if cols * rows >= code.len() {
            format!("{code}\nController pairing code\nEnter or Esc to return")
        } else {
            "Resize to show pairing code".to_owned()
        };
        let mut output = String::from("\x1b[?6l\x1b[r\x1b[0m\x1b[?25l\x1b[2J");
        for (index, line) in text
            .lines()
            .flat_map(|line| line.as_bytes().chunks(cols))
            .take(rows)
            .enumerate()
        {
            write!(
                output,
                "\x1b[{};1H{}",
                index + 1,
                std::str::from_utf8(line)?
            )?;
        }
        timeout(COMMAND_TIMEOUT, tty.write_all(output.as_bytes())).await??;
        Ok(())
    }

    async fn dismiss_pairing(&mut self, tty: &Tty) -> Result<()> {
        self.pairing = None;
        self.restoring = true;
        self.keys.retire();
        tty.discard_input()?;
        self.send(Body::RedrawView(RedrawView {
            view_revision: Some(self.route.view_revision),
        }))
        .await?;
        Ok(())
    }

    fn next_input_sequence(&mut self) -> Result<u64> {
        self.input_sequence = self
            .input_sequence
            .checked_add(1)
            .context("input sequence exhausted")?;
        Ok(self.input_sequence)
    }

    async fn paste(&mut self, sequence: u64, bytes: &[u8]) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        self.send(Body::PasteBegin(PasteBegin {
            route_token: Some(self.route.clone()),
            input_sequence: sequence,
            paste_id: id.clone(),
        }))
        .await?;
        for chunk in bytes.chunks(INPUT_CHUNK) {
            self.send(Body::PasteChunk(PasteChunk {
                paste_id: id.clone(),
                data: chunk.to_vec(),
            }))
            .await?;
        }
        self.send(Body::PasteEnd(PasteEnd { paste_id: id })).await?;
        Ok(())
    }

    async fn resize(&mut self) -> Result<()> {
        if let Some(resize) = &self.pending_resize {
            ensure!(
                Instant::now() < resize.deadline,
                "daemon resize reply timed out"
            );
            return Ok(());
        }
        let Ok((viewport, mut cell_width_px, mut cell_height_px)) = Tty::viewport_with_cell_size()
        else {
            return Ok(());
        };
        if cell_width_px == 0 || cell_height_px == 0 {
            cell_width_px = self.fallback_cell_size.0;
            cell_height_px = self.fallback_cell_size.1;
        }
        if let Some(kg) = &mut self.kitty_graphics {
            kg.set_cell_size(cell_width_px, cell_height_px);
        }
        if viewport == self.viewport || self.keys.capturing_paste() {
            return Ok(());
        }
        check_viewport_support(&self.session, viewport)?;
        self.keys.retire();
        let request_id = self
            .send(Body::ResizeViewport(ResizeViewport {
                client_id: self.route.client_id.clone(),
                connection_generation: self.route.connection_generation,
                viewport: Some(wire_viewport(viewport, cell_width_px, cell_height_px)),
            }))
            .await?;
        self.pending_resize = Some(PendingResize {
            viewport,
            request_id,
            deadline: Instant::now() + COMMAND_TIMEOUT,
        });
        Ok(())
    }

    async fn send(&mut self, body: Body) -> Result<String> {
        self.request_sequence = self
            .request_sequence
            .checked_add(1)
            .context("request sequence exhausted")?;
        let id = self.request_sequence.to_string();
        let request = self.session.envelope(Some(id.clone()), body);
        timeout(COMMAND_TIMEOUT, self.writer.envelope(&request)).await??;
        Ok(id)
    }

    async fn detach(&mut self) -> Result<u32> {
        self.send(Body::Detach(Detach {})).await?;
        Ok(0)
    }
}

fn peer_disconnected(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        // Compio's IOCP driver reports closed named-pipe writes as zero bytes.
        // Recovery still requires a final event from the daemon.
        if error.kind() == ErrorKind::WriteZero
            || error.raw_os_error().map(|code| code as u32)
                == Some(windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED)
        {
            return true;
        }
    }
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
    )
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

fn check_viewport_support(session: &Session, viewport: Viewport) -> Result<()> {
    let cols = viewport.cols.get();
    let rows = viewport.rows.get();
    ensure!(
        (cols <= LEGACY_MAX_COLS && rows <= LEGACY_MAX_ROWS)
            || session
                .capabilities
                .iter()
                .any(|name| name == ADAPTIVE_VIEWPORT_CAPABILITY),
        ProtocolFault::new(
            "ProtocolMismatch",
            &format!(
                "the running Corvid daemon supports up to {LEGACY_MAX_COLS}×{LEGACY_MAX_ROWS} cells. Restart it with this build after closing live sessions to use {cols}×{rows}"
            )
        )
    );
    Ok(())
}

fn wire_viewport(viewport: Viewport, cell_width_px: u32, cell_height_px: u32) -> WireViewport {
    WireViewport {
        cols: viewport.cols.get().into(),
        rows: viewport.rows.get().into(),
        cell_width_px: (cell_width_px > 0).then_some(cell_width_px),
        cell_height_px: (cell_height_px > 0).then_some(cell_height_px),
    }
}

fn wrap_synchronized_frame(ansi: &[u8]) -> Vec<u8> {
    const BEGIN_SYNC: &[u8] = b"\x1b[?2026h";
    const END_SYNC: &[u8] = b"\x1b[?2026l";
    let mut framed = Vec::with_capacity(BEGIN_SYNC.len() + ansi.len() + END_SYNC.len());
    framed.extend_from_slice(BEGIN_SYNC);
    framed.extend_from_slice(ansi);
    framed.extend_from_slice(END_SYNC);
    framed
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[cfg(unix)]
    #[compio::test]
    async fn a_closed_frame_acknowledgement_can_read_the_queued_terminal_exit() -> Result<()> {
        return run_compio(acknowledgement_after_peer_close).await;
    }

    #[cfg(unix)]
    async fn acknowledgement_after_peer_close() -> Result<()> {
        use corvid_protocol::FrameRole;
        use corvid_protocol::wire::TerminalExited;

        for exit_code in [Some(7), None] {
            let (client, daemon) = {
                let (client, daemon) = std::os::unix::net::UnixStream::pair()?;
                (
                    compio::net::UnixStream::from_std(client)?,
                    compio::net::UnixStream::from_std(daemon)?,
                )
            };
            let (read, write) = client.into_split();
            let (daemon_read, daemon_write) = daemon.into_split();
            let mut writer = FrameWriter::start(write, FrameRole::StructuredOnly).await?;
            let mut daemon_writer = FrameWriter::start(daemon_write, FrameRole::TuiOutput).await?;
            let daemon_reader = FrameReader::start(daemon_read, FrameRole::StructuredOnly).await?;
            let reader = FrameReader::start(read, FrameRole::TuiOutput).await?;
            // Close the outbound half explicitly so the acknowledgement is
            // guaranteed to fail even if the peer's close has not propagated.
            writer.shutdown().await?;
            let session = Session {
                role: PeerRole::Tui,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                host_id: Uuid::new_v4().to_string(),
                server_epoch: Uuid::new_v4().to_string(),
                controller_id: None,
                capabilities: Vec::new(),
                provider_profiles: Vec::new(),
                daemon_version: None,
                client_version: None,
                min_compatible_client_version: None,
            };
            let route = RouteToken {
                terminal_id: Uuid::new_v4().to_string(),
                ..Default::default()
            };
            if let Some(exit_code) = exit_code {
                daemon_writer
                    .envelope(&session.envelope(
                        None,
                        Body::TerminalExited(TerminalExited {
                            terminal_id: route.terminal_id.clone(),
                            exit_code,
                            signal: None,
                        }),
                    ))
                    .await?;
            }
            drop(daemon_writer);
            drop(daemon_reader);

            let mut client = Interactive::new(
                Connection {
                    session,
                    reader,
                    writer,
                },
                Viewport::new(80, 24)?,
                route,
                Duration::ZERO,
                None,
                false,
                false,
                false,
                String::new(),
                (0, 0),
            );
            let result = client
                .acknowledge_frame(FrameApplied {
                    render_generation: 1,
                    frame_id: 1,
                })
                .await;
            if exit_code.is_some() {
                assert_eq!(result?, exit_code);
            } else {
                assert!(result.is_err(), "an unexpected closure must still fail");
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[compio::test]
    async fn closed_named_pipe_preserves_the_queued_terminal_status() -> Result<()> {
        use compio::io::util::Splittable;
        use corvid_protocol::FrameRole;
        use corvid_protocol::windows::{CompioPipeListener, open_compio_pipe};
        use corvid_protocol::wire::TerminalExited;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_NOT_CONNECTED};

        assert!(peer_disconnected(&std::io::Error::from_raw_os_error(
            ERROR_PIPE_NOT_CONNECTED as i32
        )));
        assert!(!peer_disconnected(&std::io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED as i32
        )));

        for expected in [Some(0), Some(7), None] {
            let instance = Uuid::new_v4().simple().to_string();
            let mut listener = CompioPipeListener::bind(&instance)?;
            let (read, write) = timeout(COMMAND_TIMEOUT, open_compio_pipe(&instance))
                .await??
                .split();
            let mut daemon = timeout(COMMAND_TIMEOUT, listener.accept()).await??;
            let session = Session {
                role: PeerRole::Tui,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                host_id: Uuid::new_v4().to_string(),
                server_epoch: Uuid::new_v4().to_string(),
                controller_id: None,
                capabilities: Vec::new(),
                provider_profiles: Vec::new(),
                daemon_version: None,
                client_version: None,
                min_compatible_client_version: None,
            };
            let route = RouteToken {
                terminal_id: Uuid::new_v4().to_string(),
                ..Default::default()
            };
            let final_event = match expected {
                Some(0) => Some(Body::Detach(Detach {})),
                Some(exit_code) => Some(Body::TerminalExited(TerminalExited {
                    terminal_id: route.terminal_id.clone(),
                    exit_code,
                    signal: None,
                })),
                None => None,
            };
            {
                let mut daemon_writer =
                    FrameWriter::start(&mut daemon, FrameRole::TuiOutput).await?;
                if let Some(event) = final_event {
                    daemon_writer
                        .envelope(&session.envelope(None, event))
                        .await?;
                }
            }
            let writer = FrameWriter::start(write, FrameRole::StructuredOnly).await?;
            let reader = FrameReader::start(read, FrameRole::TuiOutput).await?;
            let mut client = Interactive::new(
                Connection {
                    session,
                    reader,
                    writer,
                },
                Viewport::new(80, 24)?,
                route,
                Duration::ZERO,
                None,
                false,
                false,
                false,
                String::new(),
                (0, 0),
            );
            if expected.is_some() {
                // Wait until the reader has queued the status before closing the server handle.
                timeout(COMMAND_TIMEOUT, async {
                    while client.incoming.frames.is_empty() {
                        compio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .context("waiting for the queued status")?;
            }
            drop(daemon);
            let result = client
                .acknowledge_frame(FrameApplied {
                    render_generation: 1,
                    frame_id: 1,
                })
                .await;
            if expected.is_some() {
                assert_eq!(result?, expected);
            } else {
                assert!(
                    result.is_err(),
                    "a pipe closure without a final status must fail"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn explicit_selection_launch_and_layout_commands_override_saved_views() {
        let remembered = || AttachOptions {
            remember_view: true,
            ..Default::default()
        };
        assert!(can_restore(&remembered()));
        assert!(!can_restore(&AttachOptions::default()));
        for options in [
            AttachOptions {
                workspace: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                tab: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                pane: Some(Uuid::new_v4().to_string()),
                ..remembered()
            },
            AttachOptions {
                launch: Some(Vec::new()),
                ..remembered()
            },
            AttachOptions {
                take_over: true,
                ..remembered()
            },
            AttachOptions {
                new_workspace: Some("Example".into()),
                ..remembered()
            },
            AttachOptions {
                new_tab: Some("Example".into()),
                ..remembered()
            },
            AttachOptions {
                claim_workspaces: vec![Uuid::new_v4()],
                ..remembered()
            },
        ] {
            assert!(!can_restore(&options));
        }
    }

    #[test]
    fn tui_terminal_modes_sync_and_clear_idempotently() {
        let mut modes = super::TuiTerminalModes::new(true);
        let mut header = corvid_protocol::wire::RenderHeader {
            kitty_keyboard_flags: Some(5),
            focus_events: Some(true),
            pointer_shape: Some(corvid_protocol::wire::PointerShape::Pointer.into()),
            ..Default::default()
        };
        let sync1 = String::from_utf8(modes.sync(&header)).unwrap();
        assert_eq!(sync1, "\x1b[=5;1u\x1b[?1004h\x1b]22;pointer\x1b\\");
        assert!(modes.sync(&header).is_empty());

        header.pointer_shape = Some(corvid_protocol::wire::PointerShape::Unspecified.into());
        assert_eq!(modes.sync(&header), b"\x1b]22;\x1b\\");

        let cleared = String::from_utf8(modes.clear()).unwrap();
        assert_eq!(cleared, "\x1b[=0;1u\x1b[?1004l");
        assert!(modes.clear().is_empty());
    }
}
