use std::path::PathBuf;

use crate::runtime::platform::decode_os_string;
use corvid_core::layout::{Axis, CloseTarget, Location, PluginPaneSpec};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, CloseView, CreateView, LaunchCommand, RouteToken, SplitAxis,
    Viewport as WireViewport,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, CLOSE_VIEW_CAPABILITY, COMMAND_HISTORY_CAPABILITY,
    CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY, STATUS_BAR_CAPABILITY,
    WRITER_RESUME_CAPABILITY,
};
use uuid::Uuid;

use crate::terminal::{Action, Keymap, Launch, TuiViewport};
use crate::workspaces::{AttachTarget, ClientRoute, Destination};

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

pub(super) async fn create_destination(
    view: &CreateView,
    revision: u64,
    plugin_panes_enabled: bool,
) -> Result<Destination, ProtocolFault> {
    use corvid_protocol::wire::create_view::Target;

    require_view(view.expected_view_revision, revision)?;
    if view.launch.is_some() && view.plugin_pane.is_some() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "launch command and plugin_pane are mutually exclusive",
        ));
    }
    if let Some(plugin) = &view.plugin_pane {
        if !plugin_panes_enabled {
            return Err(ProtocolFault::new(
                "UnsupportedCapability",
                "plugin panes were not negotiated",
            ));
        }
        if !corvid_protocol::valid_plugin_pane_create(plugin) {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid plugin pane specification",
            ));
        }
        let spec = PluginPaneSpec {
            plugin_id: plugin.plugin_id.clone(),
            view_kind: plugin.view_kind.clone(),
            title: plugin.title.clone(),
            state_json: plugin.state_json.clone(),
            status_summary: None,
        };
        return match view
            .target
            .as_ref()
            .ok_or_else(|| invalid("missing view target"))?
        {
            Target::TabLabel(label) => Ok(Destination::CreatePluginTab(label.clone(), spec)),
            Target::SplitAxis(axis) => match SplitAxis::try_from(*axis) {
                Ok(SplitAxis::Horizontal) => Ok(Destination::SplitPlugin(Axis::Horizontal, spec)),
                Ok(SplitAxis::Vertical) => Ok(Destination::SplitPlugin(Axis::Vertical, spec)),
                _ => Err(invalid("invalid split axis")),
            },
            Target::SplitPane(split) => {
                let axis = match SplitAxis::try_from(split.axis) {
                    Ok(SplitAxis::Horizontal) => Axis::Horizontal,
                    Ok(SplitAxis::Vertical) => Axis::Vertical,
                    _ => return Err(invalid("invalid split axis")),
                };
                Ok(Destination::SplitPanePlugin(
                    parse_id(&split.pane_id)?,
                    axis,
                    spec,
                ))
            }
            Target::WorkspaceLabel(_) | Target::Workspace(_) | Target::OpenPane(_) => {
                Err(ProtocolFault::new(
                    "InvalidArgument",
                    "plugin_pane requires a tab or split target",
                ))
            }
        };
    }
    let launch_spec = if let Some(command) = &view.launch {
        let mut decoded = launch(command, false)?;
        if decoded.argv.is_empty() {
            return Err(invalid("launch command requires argv"));
        }
        decoded.use_shell_env = true;
        Some(decoded)
    } else {
        None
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
            Ok(SplitAxis::Horizontal) if view.split_before => {
                Ok(Destination::SplitBefore(Axis::Horizontal, launch_spec))
            }
            Ok(SplitAxis::Vertical) if view.split_before => {
                Ok(Destination::SplitBefore(Axis::Vertical, launch_spec))
            }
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
            let pane_id = parse_id(&split.pane_id)?;
            if view.split_before {
                Ok(Destination::SplitPaneBefore(pane_id, axis, launch_spec))
            } else {
                Ok(Destination::SplitPane(pane_id, axis, launch_spec))
            }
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
        Body::TuiAction(action) => {
            let route = action
                .route_token
                .as_ref()
                .ok_or_else(|| invalid("missing TUI action route"))?;
            match corvid_protocol::wire::TuiActionKind::try_from(action.kind) {
                Ok(corvid_protocol::wire::TuiActionKind::ToggleCommandPalette) => {
                    Ok(Action::ToggleCommandPalette {
                        route: parse_route(route)?,
                    })
                }
                _ => Err(invalid("unsupported TUI action")),
            }
        }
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

    let launch_if_empty = attach
        .terminal_capabilities
        .iter()
        .any(|capability| capability == DEFAULT_SHELL_CAPABILITY);
    if launch_if_empty
        && (attach.workspace_id.is_some()
            || attach.tab_id.is_some()
            || attach.pane_id.is_some()
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || attach
                .launch
                .as_ref()
                .is_none_or(|launch| !launch.argv.is_empty()))
    {
        return Err(invalid(
            "default shell requires the default workspace and no program",
        ));
    }
    if attach.take_over
        && (attach.requested_role != AttachRole::Writer as i32
            || (attach.launch.is_some() && !launch_if_empty)
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some())
    {
        return Err(invalid(
            "pane takeover requires a writer attach to an existing pane",
        ));
    }
    let issue_resume_token = attach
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
            || attach.terminal_id.is_some()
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
    if attach.terminal_id.is_some()
        && (attach.take_over
            || attach.workspace_id.is_some()
            || attach.tab_id.is_some()
            || attach.pane_id.is_some()
            || attach.launch.is_some()
            || attach.create_workspace.is_some()
            || attach.create_tab.is_some()
            || attach.requested_role != AttachRole::Writer as i32)
    {
        return Err(invalid("terminal attach requires an id and a writer role"));
    }
    if let Some(colors) = &attach.terminal_colors
        && !corvid_protocol::valid_terminal_colors(colors)
    {
        return Err(invalid("invalid terminal colors"));
    }
    Ok(AttachTarget {
        terminal_id: parse_optional_id(attach.terminal_id.as_deref())?,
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
            && attach.terminal_id.is_none()
            && attach.expected_terminal_id.is_none()
            && attach.requested_role == AttachRole::Writer as i32
            && attach
                .launch
                .as_ref()
                .is_none_or(|launch| launch.argv.is_empty())
            && attach
                .terminal_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::ATTACH_RECOVERY_CAPABILITY),
        expected_terminal: parse_optional_id(attach.expected_terminal_id.as_deref())?,
        resume_token,
        issue_resume_token,
        terminal_colors: attach.terminal_colors.clone().map(Box::new),
        palette_shortcut_hint: sanitize_shortcut_hint(attach.palette_shortcut_hint.as_deref()),
        plugin_panes_enabled: attach
            .terminal_capabilities
            .iter()
            .any(|cap| cap == corvid_protocol::PLUGIN_PANES_CAPABILITY),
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
            workspace_ui: attach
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
            tabs: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == "tabs.v1"),
            panes: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == CREATE_VIEW_CAPABILITY),
            close: attach
                .terminal_capabilities
                .iter()
                .any(|name| name == CLOSE_VIEW_CAPABILITY),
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
    let total: usize = command.argv.iter().map(Vec::len).sum();
    if command.argv.len() > 128
        || total > 64 * 1024
        || command.argv.first().is_some_and(Vec::is_empty)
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
    let mut argv = Vec::with_capacity(command.argv.len());
    for bytes in &command.argv {
        argv.push(
            decode_os_string(bytes).ok_or_else(|| invalid("invalid launch argument encoding"))?,
        );
    }
    let bare_command = argv
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|name| !name.is_empty() && !name.contains('/') && !name.contains('\\'));
    Ok(Launch {
        argv,
        cwd,
        display_label: None,
        if_empty,
        use_shell_env: bare_command,
    })
}

pub(super) fn wire_route(route: ClientRoute) -> RouteToken {
    RouteToken {
        client_id: route.client_id.to_string(),
        connection_generation: route.connection_generation,
        view_revision: route.view_revision,
        terminal_id: route
            .terminal_id
            .map_or_else(String::new, |id| id.to_string()),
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

pub(super) fn parse_client_route(route: &RouteToken) -> Result<ClientRoute, ProtocolFault> {
    let terminal_id = if route.terminal_id.is_empty() {
        None
    } else {
        Some(Uuid::parse_str(&route.terminal_id).map_err(|_| invalid("invalid terminal ID"))?)
    };
    Ok(ClientRoute {
        client_id: Uuid::parse_str(&route.client_id)
            .map_err(|_| invalid("invalid route client ID"))?,
        terminal_id,
        connection_generation: route.connection_generation,
        view_revision: route.view_revision,
        writer_lease_generation: route.writer_lease_generation,
    })
}

pub(super) fn invalid(message: &str) -> ProtocolFault {
    ProtocolFault::new("InvalidMessage", message)
}

fn sanitize_shortcut_hint(raw: Option<&str>) -> Option<String> {
    let cleaned = corvid_core::layout::clean_title(raw?);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded: String = trimmed.chars().take(24).collect();
    (!bounded.is_empty()).then_some(bounded)
}

pub(super) fn paste_id(id: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(id).map_err(|_| invalid("invalid paste ID"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::create_view::Target;
    use corvid_protocol::wire::{SplitPane, ViewSelection};
    use std::ffi::OsString;

    #[compio::test]
    async fn create_destination_handles_launch_targets() {
        let pane_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();

        let (cwd_bytes, expected_cwd): (&[u8], &std::path::Path) = if cfg!(windows) {
            (b"C:\\tmp", std::path::Path::new("C:\\tmp"))
        } else {
            (b"/tmp", std::path::Path::new("/tmp"))
        };
        let generic_tab = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec(), b"--resume".to_vec(), b"abc".to_vec()],
                cwd: Some(cwd_bytes.to_vec()),
            }),
            plugin_pane: None,
            split_before: false,
        };
        assert!(matches!(
            create_destination(&generic_tab, 2, false).await,
            Ok(Destination::CreateTab(ref label, Some(ref launch)))
                if label.is_empty()
                    && launch.use_shell_env
                    && launch.argv
                        == vec![OsString::from("claude"), "--resume".into(), "abc".into()]
                    && launch.cwd.as_deref() == Some(expected_cwd)
        ));

        let generic_split = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Vertical as i32)),
            launch: Some(LaunchCommand {
                argv: vec![b"codex".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        };
        assert!(matches!(
            create_destination(&generic_split, 2, false).await,
            Ok(Destination::Split(Axis::Vertical, Some(ref launch)))
                if launch.use_shell_env && launch.argv == vec![OsString::from("codex")]
        ));

        let split_before = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: true,
        };
        assert!(matches!(
            create_destination(&split_before, 2, false).await,
            Ok(Destination::SplitBefore(Axis::Horizontal, Some(ref launch)))
                if launch.use_shell_env && launch.argv == vec![OsString::from("claude")]
        ));

        let split_pane = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitPane(SplitPane {
                pane_id: pane_id.to_string(),
                axis: SplitAxis::Vertical as i32,
            })),
            launch: Some(LaunchCommand {
                argv: vec![b"agy".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        };
        assert!(matches!(
            create_destination(&split_pane, 2, false).await,
            Ok(Destination::SplitPane(id, Axis::Vertical, Some(ref launch)))
                if id == pane_id && launch.argv == vec![OsString::from("agy")]
        ));

        let open_pane = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::OpenPane(ViewSelection {
                workspace_id: workspace_id.to_string(),
                tab_id: tab_id.to_string(),
                pane_id: pane_id.to_string(),
            })),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        };
        assert!(matches!(
            create_destination(&open_pane, 2, false).await,
            Ok(Destination::Open(_, Some(ref launch)))
                if launch.argv == vec![OsString::from("claude")]
        ));

        let generic_empty = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand::default()),
            plugin_pane: None,
            split_before: false,
        };
        assert!(create_destination(&generic_empty, 2, false).await.is_err());

        let generic_workspace = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::WorkspaceLabel("ws".into())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        };
        assert!(
            create_destination(&generic_workspace, 2, false)
                .await
                .is_err()
        );

        let plugin_spec = corvid_protocol::wire::PluginPaneCreate {
            plugin_id: "corvid.code-reader".into(),
            view_kind: "code_reader".into(),
            title: Some("Code Reader".into()),
            state_json: Some(r#"{"path":"src/lib.rs"}"#.into()),
        };
        let plugin_tab = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            launch: None,
            plugin_pane: Some(plugin_spec.clone()),
            split_before: false,
        };
        assert_eq!(
            create_destination(&plugin_tab, 2, false)
                .await
                .err()
                .map(|e| e.code),
            Some("UnsupportedCapability".to_owned())
        );
        assert!(matches!(
            create_destination(&plugin_tab, 2, true).await,
            Ok(Destination::CreatePluginTab(ref label, ref spec))
                if label.is_empty() && spec.plugin_id == "corvid.code-reader"
        ));

        let plugin_split = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            launch: None,
            plugin_pane: Some(plugin_spec.clone()),
            split_before: false,
        };
        assert!(matches!(
            create_destination(&plugin_split, 2, true).await,
            Ok(Destination::SplitPlugin(Axis::Horizontal, ref spec))
                if spec.view_kind == "code_reader"
        ));

        let plugin_and_launch = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: Some(plugin_spec.clone()),
            split_before: false,
        };
        assert!(
            create_destination(&plugin_and_launch, 2, true)
                .await
                .is_err()
        );

        let plugin_workspace = CreateView {
            expected_view_revision: Some(2),
            target: Some(Target::WorkspaceLabel("ws".into())),
            launch: None,
            plugin_pane: Some(plugin_spec),
            split_before: false,
        };
        assert!(
            create_destination(&plugin_workspace, 2, true)
                .await
                .is_err()
        );
    }
}
