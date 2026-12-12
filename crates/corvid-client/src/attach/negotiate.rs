use std::ffi::OsString;

use anyhow::{Context, Result, bail, ensure};
use corvid_core::Viewport;
use corvid_protocol::controller::PAIR_CAPABILITY;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, LaunchCommand, RouteToken, Viewport as WireViewport,
};
use corvid_protocol::{
    ADAPTIVE_VIEWPORT_CAPABILITY, CLIPBOARD_WRITE_CAPABILITY, CLOSE_VIEW_CAPABILITY,
    COMMAND_HISTORY_CAPABILITY, CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY,
    PANE_WRITERS_CAPABILITY, ProtocolFault, RESPONSE_NOTIFICATION_CAPABILITY,
    STATUS_BAR_CAPABILITY, Session,
};

use super::tty_ui::{ResponseNotification, clipboard_write_enabled};
use super::{AttachOptions, LEGACY_MAX_COLS, LEGACY_MAX_ROWS};
use crate::AttachRecovery;
use crate::transport::endpoint::TuiConnection;
use uuid::Uuid;

pub(super) fn workspace_ui(connection: &TuiConnection, pane_writer: bool) -> bool {
    pane_writer
        && std::env::var_os("CORVID_LEGACY_TUI").is_none_or(|value| value != "1")
        && connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::WORKSPACE_UI_CAPABILITY)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn request_attach(
    mut connection: TuiConnection,
    viewport: Viewport,
    cell_size: (u32, u32),
    probe: &crate::attach::tty::colors::TtyProbe,
    options: AttachOptions,
    pane_writer: bool,
    offer_recovery: bool,
    implicit_takeover: bool,
) -> Result<(
    TuiConnection,
    RouteToken,
    Option<corvid_protocol::wire::ViewSelection>,
)> {
    check_viewport_support(connection.session(), viewport)?;
    let mut terminal_capabilities = vec!["legacy_vt.v1".into(), "tabs.v1".into()];
    for capability in [
        PAIR_CAPABILITY,
        STATUS_BAR_CAPABILITY,
        corvid_protocol::VIEW_TITLES_CAPABILITY,
        CLOSE_VIEW_CAPABILITY,
        corvid_protocol::SESSION_CLIENTS_CAPABILITY,
    ] {
        if connection
            .session()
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
            .session()
            .capabilities
            .iter()
            .any(|name| name == PANE_WRITERS_CAPABILITY)
    {
        terminal_capabilities.push(PANE_WRITERS_CAPABILITY.into());
    }
    if clipboard_write_enabled(connection.session()) {
        terminal_capabilities.push(CLIPBOARD_WRITE_CAPABILITY.into());
    }
    if connection
        .session()
        .capabilities
        .iter()
        .any(|name| name == COMMAND_HISTORY_CAPABILITY)
    {
        terminal_capabilities.push(COMMAND_HISTORY_CAPABILITY.into());
    }
    if ResponseNotification::negotiate(connection.session()).is_some() {
        terminal_capabilities.push(RESPONSE_NOTIFICATION_CAPABILITY.into());
        if connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY)
        {
            terminal_capabilities.push(corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY.into());
        }
    }
    if connection
        .session()
        .capabilities
        .iter()
        .any(|name| name == CREATE_VIEW_CAPABILITY)
    {
        terminal_capabilities.push(CREATE_VIEW_CAPABILITY.into());
    }
    if probe.kitty_graphics
        && connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_GRAPHICS_CAPABILITY)
    {
        terminal_capabilities.push(corvid_protocol::KITTY_GRAPHICS_CAPABILITY.into());
    }
    if probe.kitty_graphics
        && connection
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::KITTY_DND_CAPABILITY)
    {
        terminal_capabilities.push(corvid_protocol::KITTY_DND_CAPABILITY.into());
    }
    let launch_if_empty = options.launch_if_empty
        && connection
            .session()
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
                .session()
                .capabilities
                .iter()
                .any(|name| name == capability)
        });
    let take_over = options.take_over || (implicit_takeover && can_resume);
    let workspace_directory_supported = connection
        .session()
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
        offer_recovery && AttachRecovery::request(connection.session(), &mut attach);
    let reply = connection.exchange(Body::Attach(attach.clone())).await?;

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

pub(super) fn check_viewport_support(session: &Session, viewport: Viewport) -> Result<()> {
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

pub(super) fn wire_viewport(
    viewport: Viewport,
    cell_width_px: u32,
    cell_height_px: u32,
) -> WireViewport {
    WireViewport {
        cols: viewport.cols.get().into(),
        rows: viewport.rows.get().into(),
        cell_width_px: (cell_width_px > 0).then_some(cell_width_px),
        cell_height_px: (cell_height_px > 0).then_some(cell_height_px),
    }
}
