use std::path::PathBuf;

use crate::runtime::platform::decode_os_string;
use corvid_core::agent::Provider;
use corvid_core::layout::{Axis, CloseTarget, Location};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::ProtocolFault;
use corvid_protocol::controller::PAIR_CAPABILITY;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, CloseView, CreateView, LaunchCommand, RouteToken, SplitAxis,
    Viewport as WireViewport,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY,
    CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY, LEGACY_DEFAULT_LAUNCH_CAPABILITY,
    STATUS_BAR_CAPABILITY, WRITER_RESUME_CAPABILITY,
};
use uuid::Uuid;

use crate::agents::provider_registry::ProviderRegistry;
use crate::terminal::{Action, Keymap, Launch, TuiViewport};
use crate::workspaces::{AttachTarget, Destination};

const MAX_INPUT_CHUNK: usize = 8192;

pub(super) fn exact_destination(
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

fn legacy_agent_launch(
    view: &CreateView,
    providers: &ProviderRegistry,
) -> Result<Option<Launch>, ProtocolFault> {
    if let Some(raw) = view.agent_provider_id.as_deref() {
        let id = corvid_core::agent::ProviderId::parse(raw)
            .ok_or_else(|| invalid("invalid agent_provider_id"))?;
        let program = providers
            .launch_program(&id)
            .ok_or_else(|| invalid("unknown or non-launchable agent_provider_id"))?
            .to_owned();
        let label = providers
            .display_name(&id)
            .unwrap_or_else(|| id.as_str())
            .to_owned();
        let provider = id.into_known_provider().unwrap_or(Provider::Terminal);
        return Ok(Some(Launch {
            argv: Vec::new(),
            cwd: None,
            provider: Some(provider),
            provider_program: Some(program),
            provider_label: Some(label),
            if_empty: false,
            use_shell_env: true,
        }));
    }
    let provider = view
        .agent_provider
        .map(|id| {
            crate::agents::provider::from_wire(id)
                .ok_or_else(|| invalid("unsupported managed agent provider"))
        })
        .transpose()?;
    Ok(provider.map(|provider| Launch {
        argv: Vec::new(),
        cwd: None,
        provider: Some(provider),
        provider_program: None,
        provider_label: Some(provider.label().to_owned()),
        if_empty: false,
        use_shell_env: true,
    }))
}

pub(super) async fn create_destination(
    view: &CreateView,
    revision: u64,
    providers: &ProviderRegistry,
) -> Result<Destination, ProtocolFault> {
    use corvid_protocol::wire::create_view::Target;

    require_view(view.expected_view_revision, revision)?;
    if view.launch.is_some() && (view.agent_provider.is_some() || view.agent_provider_id.is_some())
    {
        return Err(invalid(
            "cannot combine generic launch with legacy agent provider fields",
        ));
    }
    let launch_spec = if let Some(command) = &view.launch {
        let mut decoded = launch(command, false)?;
        if decoded.argv.is_empty() && decoded.provider.is_none() {
            return Err(invalid("launch command requires argv"));
        }
        decoded.use_shell_env = true;
        Some(decoded)
    } else {
        legacy_agent_launch(view, providers)?
    };
    match view
        .target
        .as_ref()
        .ok_or_else(|| invalid("missing view target"))?
    {
        Target::WorkspaceLabel(label) => {
            if launch_spec.is_some() {
                return Err(invalid("launch command requires a tab or pane target"));
            }
            Ok(Destination::CreateWorkspace(label.clone(), None))
        }
        Target::Workspace(workspace) => {
            if launch_spec.is_some() {
                return Err(invalid("launch command requires a tab or pane target"));
            }
            Ok(Destination::CreateWorkspace(
                workspace.label.clone(),
                Some(crate::workspaces::directories::resolve(workspace.directory.clone()).await?),
            ))
        }
        Target::TabLabel(label) if label.is_empty() && launch_spec.is_none() => {
            Ok(Destination::Tab(crate::terminal::TabCommand::Create))
        }
        Target::TabLabel(label) => Ok(Destination::CreateTab(label.clone(), launch_spec)),
        Target::SplitAxis(axis) => match SplitAxis::try_from(*axis) {
            Ok(SplitAxis::Horizontal) => Ok(Destination::Split(Axis::Horizontal, launch_spec)),
            Ok(SplitAxis::Vertical) => Ok(Destination::Split(Axis::Vertical, launch_spec)),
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
                launch_spec,
            ))
        }
        Target::OpenPane(view) => Ok(Destination::Open(parse_selection(view)?, launch_spec)),
    }
}

pub(super) fn parse_selection(
    view: &corvid_protocol::wire::ViewSelection,
) -> Result<Location, ProtocolFault> {
    Ok(Location {
        workspace: parse_id(&view.workspace_id)?,
        tab: parse_id(&view.tab_id)?,
        pane: parse_id(&view.pane_id)?,
    })
}

pub(super) fn close_target(view: &CloseView, revision: u64) -> Result<CloseTarget, ProtocolFault> {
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

pub(super) fn require_view(expected: Option<u64>, current: u64) -> Result<(), ProtocolFault> {
    if expected != Some(current) {
        return Err(ProtocolFault::new(
            "StaleRoute",
            "view revision has changed",
        ));
    }
    Ok(())
}

pub(super) fn parse_id(id: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(id).map_err(|_| invalid("invalid layout ID"))
}

pub(super) fn command(client: Uuid, body: &Body) -> Result<Action, ProtocolFault> {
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

pub(super) async fn attach_target(attach: &Attach) -> Result<AttachTarget, ProtocolFault> {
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
                Some(crate::workspaces::directories::resolve(path.clone()).await?)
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

pub(super) fn parse_optional_id(id: Option<&str>) -> Result<Option<Uuid>, ProtocolFault> {
    id.map(Uuid::parse_str)
        .transpose()
        .map_err(|_| invalid("invalid layout ID"))
}

pub(super) fn viewport(value: Option<&WireViewport>) -> Result<Viewport, ProtocolFault> {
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

pub(super) fn launch(command: &LaunchCommand, if_empty: bool) -> Result<Launch, ProtocolFault> {
    let provider = command
        .agent_provider
        .map(|id| {
            crate::agents::provider::from_wire(id)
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

pub(super) fn wire_route(route: InputRoute) -> RouteToken {
    RouteToken {
        client_id: route.client_id.to_string(),
        connection_generation: route.connection_generation,
        view_revision: route.view_revision,
        terminal_id: route.terminal_id.to_string(),
        writer_lease_generation: route.writer_lease_generation,
    }
}

pub(super) fn parse_route(route: &RouteToken) -> Result<InputRoute, ProtocolFault> {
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

pub(super) fn invalid(message: &str) -> ProtocolFault {
    ProtocolFault::new("InvalidMessage", message)
}

pub(super) fn paste_id(id: &str) -> Result<Uuid, ProtocolFault> {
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
            launch: None,
        };
        assert!(matches!(
            create_destination(&new_tab, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::CreateTab(ref label, Some(ref launch)))
                if label.is_empty() && launch.provider == Some(Provider::Claude)
        ));

        let split = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            agent_provider: Some(AgentProvider::Codex as i32),
            agent_provider_id: None,
            launch: None,
        };
        assert!(matches!(
            create_destination(&split, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::Split(Axis::Horizontal, Some(ref launch)))
                if launch.provider == Some(Provider::Codex)
        ));

        let split_pane = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitPane(SplitPane {
                pane_id: pane_id.to_string(),
                axis: SplitAxis::Vertical as i32,
            })),
            agent_provider: Some(AgentProvider::Antigravity as i32),
            agent_provider_id: None,
            launch: None,
        };
        assert!(matches!(
            create_destination(&split_pane, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::SplitPane(id, Axis::Vertical, Some(ref launch)))
                if id == pane_id && launch.provider == Some(Provider::Antigravity)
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
            launch: None,
        };
        assert!(matches!(
            create_destination(&open_pane, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::Open(_, Some(ref launch)))
                if launch.provider == Some(Provider::Claude)
        ));

        let workspace_target = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::WorkspaceLabel("ws".into())),
            agent_provider: Some(AgentProvider::Claude as i32),
            agent_provider_id: None,
            launch: None,
        };
        assert!(
            create_destination(&workspace_target, 2, &ProviderRegistry::builtin())
                .await
                .is_err()
        );

        let custom_ok = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: None,
            agent_provider_id: Some("claude".into()),
            launch: None,
        };
        assert!(matches!(
            create_destination(&custom_ok, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::CreateTab(ref label, Some(ref launch)))
                if label.is_empty() && launch.provider_program.as_deref() == Some("claude")
        ));

        let custom_bad = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: None,
            agent_provider_id: Some("nonexistent-provider".into()),
            launch: None,
        };
        assert!(
            create_destination(&custom_bad, 2, &ProviderRegistry::builtin())
                .await
                .is_err()
        );

        let generic_tab = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: None,
            agent_provider_id: None,
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec(), b"--resume".to_vec(), b"abc".to_vec()],
                cwd: Some(b"/tmp".to_vec()),
                ..Default::default()
            }),
        };
        assert!(matches!(
            create_destination(&generic_tab, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::CreateTab(ref label, Some(ref launch)))
                if label.is_empty()
                    && launch.use_shell_env
                    && launch.provider.is_none()
                    && launch.argv == vec![std::ffi::OsString::from("claude"), "--resume".into(), "abc".into()]
                    && launch.cwd.as_deref() == Some(std::path::Path::new("/tmp"))
        ));

        let generic_split = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Vertical as i32)),
            launch: Some(LaunchCommand {
                argv: vec![b"codex".to_vec()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            create_destination(&generic_split, 2, &ProviderRegistry::builtin()).await,
            Ok(Destination::Split(Axis::Vertical, Some(ref launch)))
                if launch.use_shell_env && launch.argv == vec![std::ffi::OsString::from("codex")]
        ));

        let generic_empty = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand::default()),
            ..Default::default()
        };
        assert!(
            create_destination(&generic_empty, 2, &ProviderRegistry::builtin())
                .await
                .is_err()
        );

        let generic_combined = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            agent_provider: Some(AgentProvider::Claude as i32),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            create_destination(&generic_combined, 2, &ProviderRegistry::builtin())
                .await
                .is_err()
        );

        let generic_workspace = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::WorkspaceLabel("ws".into())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            create_destination(&generic_workspace, 2, &ProviderRegistry::builtin())
                .await
                .is_err()
        );
    }
}
