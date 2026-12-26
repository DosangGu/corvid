use std::num::NonZeroU16;
use std::sync::Arc;

use super::focus::FocusReply;
use anyhow::{Result, bail, ensure};
#[cfg(windows)]
use corvid_client::WslDistribution;
use corvid_client::view_state::{SavedView, Target as SavedTarget};
use corvid_client::{ControlEndpoint, RemoteHost, SshAlias};
use corvid_protocol::snapshot::SynchronizedSnapshot;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    ClientState, TerminalHistory, TerminalState, ViewSelection, Viewport, WheelEncoding,
    WorkspaceState,
};
pub use corvid_vt::mouse::{MouseAction, MouseButtonCode, MouseEventReport};
use uuid::Uuid;

pub const MAX_INPUT: usize = 64 * 1024;
pub(super) type HistoryReply = std::result::Result<TerminalHistory, String>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Destination {
    Local,
    DirectLocal,
    Ssh(SshAlias),
    DirectSsh(SshAlias),
    #[cfg(windows)]
    Wsl(WslDistribution),
    #[cfg(windows)]
    DirectWsl(WslDistribution),
}

#[derive(Clone)]
pub enum AttachTarget {
    Terminal {
        endpoint: ControlEndpoint,
        run: super::focus::FocusRunKey,
    },
    RestoreSessions {
        view: ViewSelection,
        host_id: String,
        pane_only: bool,
        automatic_epoch: Option<String>,
        mode: Option<corvid_protocol::wire::SessionRestoreMode>,
    },
    Default,
    FreshDefault,
    Direct {
        workspace_id: Option<String>,
        label: Option<String>,
        directory: Option<String>,
    },
    NewWorkspace {
        label: String,
        directory: Option<String>,
        endpoint: ControlEndpoint,
        host_id: String,
    },
    Restore(SavedView),
    Reconnect {
        view: ViewSelection,
        host_id: String,
        epoch: String,
        terminal_id: String,
        writer_resume_token: Option<Uuid>,
        endpoint: Option<ControlEndpoint>,
    },
    Pane(ViewSelection, bool),
    OpenPane {
        view: ViewSelection,
        host_id: String,
    },
    Workspace {
        id: String,
        host_id: String,
        new_tab: Option<String>,
    },
    Takeover {
        view: ViewSelection,
        host_id: String,
        terminal_id: String,
    },
}

impl Destination {
    pub fn is_direct(&self) -> bool {
        match self {
            Self::DirectLocal | Self::DirectSsh(_) => true,
            #[cfg(windows)]
            Self::DirectWsl(_) => true,
            _ => false,
        }
    }

    pub fn with_daemon_mode(&self, use_daemon: bool) -> Self {
        match (self, use_daemon) {
            (Self::Local | Self::DirectLocal, true) => Self::Local,
            (Self::Local | Self::DirectLocal, false) => Self::DirectLocal,
            (Self::Ssh(alias) | Self::DirectSsh(alias), true) => Self::Ssh(alias.clone()),
            (Self::Ssh(alias) | Self::DirectSsh(alias), false) => Self::DirectSsh(alias.clone()),
            #[cfg(windows)]
            (Self::Wsl(distribution) | Self::DirectWsl(distribution), true) => {
                Self::Wsl(distribution.clone())
            }
            #[cfg(windows)]
            (Self::Wsl(distribution) | Self::DirectWsl(distribution), false) => {
                Self::DirectWsl(distribution.clone())
            }
        }
    }

    pub fn from_endpoint(endpoint: &ControlEndpoint) -> Result<Self> {
        Ok(match endpoint {
            ControlEndpoint::Local(_) => Self::Local,
            ControlEndpoint::Ssh(alias) => Self::Ssh(SshAlias::new(alias.as_str().to_owned())?),
            #[cfg(windows)]
            ControlEndpoint::Wsl(distribution) => {
                Self::Wsl(WslDistribution::new(distribution.as_str().to_owned())?)
            }
            #[cfg(not(windows))]
            ControlEndpoint::Wsl(_) => bail!("WSL requires Windows"),
        })
    }

    pub fn saved_target(&self) -> SavedTarget {
        match self {
            Self::Local | Self::DirectLocal => SavedTarget::Local,
            Self::Ssh(alias) | Self::DirectSsh(alias) => SavedTarget::Ssh {
                alias: alias.as_str().to_owned(),
            },
            #[cfg(windows)]
            Self::Wsl(distribution) | Self::DirectWsl(distribution) => SavedTarget::Wsl {
                distribution: distribution.as_str().to_owned(),
            },
        }
    }

    pub fn from_saved(target: SavedTarget) -> Result<Self> {
        match target {
            SavedTarget::Local => Ok(Self::Local),
            SavedTarget::Ssh { alias } => Ok(Self::Ssh(SshAlias::new(alias)?)),
            #[cfg(windows)]
            SavedTarget::Wsl { distribution } => Ok(Self::Wsl(WslDistribution::new(distribution)?)),
            _ => bail!("saved connection is unavailable on this platform"),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Local | Self::DirectLocal => "Local",
            Self::Ssh(alias) | Self::DirectSsh(alias) => alias.as_str(),
            #[cfg(windows)]
            Self::Wsl(distribution) | Self::DirectWsl(distribution) => distribution.as_str(),
        }
    }

    pub(crate) fn remote(&self) -> Option<RemoteHost> {
        match self {
            Self::Local | Self::DirectLocal | Self::DirectSsh(_) => None,
            #[cfg(windows)]
            Self::DirectWsl(_) => None,
            Self::Ssh(alias) => Some(RemoteHost::Ssh(alias.clone())),
            #[cfg(windows)]
            Self::Wsl(distribution) => Some(RemoteHost::Wsl(distribution.clone())),
        }
    }

    pub(crate) fn remote_host_label(&self) -> Option<String> {
        match self {
            Self::Local | Self::DirectLocal => None,
            Self::Ssh(alias) | Self::DirectSsh(alias) => Some(alias.as_str().to_owned()),
            #[cfg(windows)]
            Self::Wsl(distribution) | Self::DirectWsl(distribution) => {
                Some(distribution.as_str().to_owned())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub rows: NonZeroU16,
    pub cols: NonZeroU16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

impl Grid {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self::with_cell_size(rows, cols, 0, 0)
    }

    pub fn with_cell_size(rows: u16, cols: u16, cell_width_px: u32, cell_height_px: u32) -> Self {
        Self {
            rows: NonZeroU16::new(rows.clamp(2, 100)).unwrap(),
            cols: NonZeroU16::new(cols.clamp(2, 300)).unwrap(),
            cell_width_px,
            cell_height_px,
        }
    }

    pub(super) fn wire(self) -> Viewport {
        Viewport {
            cols: self.cols.get().into(),
            rows: self.rows.get().into(),
            cell_width_px: (self.cell_width_px > 0).then_some(self.cell_width_px),
            cell_height_px: (self.cell_height_px > 0).then_some(self.cell_height_px),
        }
    }

    pub(super) fn read(viewport: Viewport) -> Result<Self> {
        let grid = Self::with_cell_size(
            viewport.rows.try_into()?,
            viewport.cols.try_into()?,
            viewport.cell_width_px.unwrap_or(0),
            viewport.cell_height_px.unwrap_or(0),
        );
        ensure!(
            viewport.cols == u32::from(grid.cols.get())
                && viewport.rows == u32::from(grid.rows.get()),
            "daemon returned an unsupported viewport"
        );
        Ok(grid)
    }

    pub(super) fn matches_viewport(self, other: Self, check_cell_size: bool) -> bool {
        self.rows == other.rows
            && self.cols == other.cols
            && (!check_cell_size
                || other.cell_width_px == 0
                || (self.cell_width_px == other.cell_width_px
                    && self.cell_height_px == other.cell_height_px))
    }
}

#[derive(Clone, Default)]
pub struct Inventory {
    pub workspaces: Vec<WorkspaceState>,
    pub terminals: Vec<TerminalState>,
    pub clients: Vec<ClientState>,
    pub hub_snapshot: Option<corvid_hub::HostSnapshot>,
}

impl Inventory {
    pub(crate) fn read(state: &SynchronizedSnapshot) -> Self {
        let mut inventory = Self::default();
        for entity in state.snapshot().entities() {
            match &entity.body {
                Some(EntityBody::Workspace(workspace)) => {
                    inventory.workspaces.push(workspace.clone())
                }
                Some(EntityBody::Terminal(terminal)) => inventory.terminals.push(terminal.clone()),
                Some(EntityBody::Client(client)) => inventory.clients.push(client.clone()),
                _ => {}
            }
        }
        inventory.hub_snapshot = corvid_hub::extract_host_snapshot(state).ok();
        inventory
    }

    pub fn live(&self, selection: &ViewSelection) -> bool {
        self.terminals
            .iter()
            .any(|terminal| terminal.location.as_ref() == Some(selection))
    }

    pub fn has_writer(&self, selection: &ViewSelection) -> bool {
        self.clients
            .iter()
            .any(|client| client.active_selection() == Some(selection))
    }

    pub fn exit_status(
        &self,
        selection: &ViewSelection,
    ) -> Option<&corvid_protocol::wire::TerminalExitStatus> {
        self.terminals
            .iter()
            .find(|terminal| terminal.location.as_ref() == Some(selection))?
            .exit_status
            .as_ref()
    }

    pub fn tab_exit_status(
        &self,
        workspace_id: &str,
        tab_id: &str,
    ) -> Option<&corvid_protocol::wire::TerminalExitStatus> {
        self.terminals.iter().find_map(|terminal| {
            let location = terminal.location.as_ref()?;
            (location.workspace_id == workspace_id && location.tab_id == tab_id)
                .then_some(terminal.exit_status.as_ref())
                .flatten()
        })
    }

    pub fn has_running_terminal_in_pane(&self, selection: &ViewSelection) -> bool {
        self.terminals.iter().any(|terminal| {
            terminal.exit_status.is_none() && terminal.location.as_ref() == Some(selection)
        })
    }

    pub fn has_running_terminal_in_tab(&self, workspace_id: &str, tab_id: &str) -> bool {
        self.terminals.iter().any(|terminal| {
            terminal.exit_status.is_none()
                && terminal.location.as_ref().is_some_and(|location| {
                    location.workspace_id == workspace_id && location.tab_id == tab_id
                })
        })
    }

    pub fn has_running_terminal_in_workspace(&self, workspace_id: &str) -> bool {
        self.terminals.iter().any(|terminal| {
            terminal.exit_status.is_none()
                && terminal
                    .location
                    .as_ref()
                    .is_some_and(|location| location.workspace_id == workspace_id)
        })
    }

    pub fn plugin_pane_node(
        &self,
        selection: &ViewSelection,
    ) -> Option<&corvid_protocol::wire::LayoutNodeState> {
        let workspace = self
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == selection.workspace_id)?;
        let tab = workspace
            .tabs
            .iter()
            .find(|tab| tab.tab_id == selection.tab_id)?;
        tab.nodes.iter().find(|node| {
            node.plugin_pane.is_some()
                && matches!(
                    &node.body,
                    Some(corvid_protocol::wire::layout_node_state::Body::PaneId(id))
                        if id == &selection.pane_id
                )
        })
    }

    pub fn is_plugin_pane(&self, selection: &ViewSelection) -> bool {
        self.plugin_pane_node(selection).is_some()
    }
}

#[derive(Clone)]
pub struct Ui {
    pub restore_supported: bool,
    pub recovery_supported: bool,
    pub restore_results: Vec<corvid_protocol::wire::PaneRestoreResult>,
    pub restore_unavailable: bool,
    pub create_view_launch_supported: bool,
    pub plugin_panes_supported: bool,
    pub host_id: Option<String>,
    pub epoch: Option<String>,
    pub endpoint: Option<ControlEndpoint>,
    pub terminal_id: Option<String>,
    pub selected: Option<ViewSelection>,
    pub inventory: Option<Arc<Inventory>>,
    pub inventory_ready: bool,
    pub message: String,
    pub connected: bool,
    pub changing: bool,
    pub restart_supported: bool,
    pub session_clients_supported: bool,
    pub closed_view: bool,
    pub reconnecting: bool,
    pub ssh_offline: bool,
    pub reconnect_target: Option<AttachTarget>,
    pub inventory_offline: bool,
    pub remote_host: Option<String>,
    pub daemon_upgrade_available: Option<(String, String)>,
    pub direct_mode: bool,
}

impl Ui {
    pub(super) fn initial(destination: &Destination) -> Self {
        Self {
            restore_supported: false,
            recovery_supported: false,
            restore_results: Vec::new(),
            restore_unavailable: false,
            create_view_launch_supported: false,
            plugin_panes_supported: false,
            host_id: None,
            epoch: None,
            endpoint: None,
            terminal_id: None,
            selected: None,
            inventory: None,
            inventory_ready: false,
            message: match destination {
                Destination::Local | Destination::DirectLocal => {
                    "Opening the local terminal…".into()
                }
                Destination::DirectSsh(_) => "Connecting over SSH…".into(),
                #[cfg(windows)]
                Destination::DirectWsl(_) => "Opening WSL terminal…".into(),
                _ => "Connecting to Corvid…".into(),
            },
            connected: false,
            changing: true,
            restart_supported: false,
            session_clients_supported: false,
            closed_view: false,
            reconnecting: false,
            ssh_offline: false,
            reconnect_target: None,
            inventory_offline: false,
            remote_host: destination.remote_host_label(),
            daemon_upgrade_available: None,
            direct_mode: destination.is_direct(),
        }
    }

    pub fn can_write(&self) -> bool {
        self.connected
    }

    pub fn can_close(&self) -> bool {
        self.can_write() && !self.changing
    }

    pub fn can_restart(&self) -> bool {
        self.can_write() && self.restart_supported && !self.changing && !self.direct_mode
    }

    pub fn can_reorder_tabs(&self) -> bool {
        self.can_write() && self.inventory_ready && !self.changing
    }

    pub fn keeps_terminal_view(&self) -> bool {
        self.connected || self.reconnecting
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelTarget {
    Scrollback,
    LegacyScrollback,
    Mouse(WheelEncoding),
    Cursor { application: bool },
}

pub struct PluginFocusActivation {
    pub view_epoch: u64,
    pub revision: u64,
    pub reply: FocusReply,
}

pub(super) fn in_pane(ui: &Ui, pane: &str) -> bool {
    ui.selected
        .as_ref()
        .is_some_and(|selection| selection.pane_id == pane)
}

#[cfg(test)]
pub(super) fn mouse_report(encoding: WheelEncoding, report: MouseEventReport) -> Option<Vec<u8>> {
    mouse_report_with_pixels(encoding, false, report)
}

pub(super) fn mouse_report_with_pixels(
    encoding: WheelEncoding,
    sgr_pixels: bool,
    report: MouseEventReport,
) -> Option<Vec<u8>> {
    corvid_vt::mouse::encode_mouse_report(encoding, sgr_pixels, report)
}

#[cfg(test)]
pub(super) fn wheel_report(
    encoding: WheelEncoding,
    cell: (u16, u16),
    rows: isize,
    modifiers: u8,
) -> Option<Vec<u8>> {
    wheel_report_with_pixels(encoding, false, cell, None, rows, modifiers)
}

pub(super) fn wheel_report_with_pixels(
    encoding: WheelEncoding,
    sgr_pixels: bool,
    cell: (u16, u16),
    pixel: Option<(u16, u16)>,
    rows: isize,
    modifiers: u8,
) -> Option<Vec<u8>> {
    corvid_vt::mouse::encode_wheel_report(encoding, sgr_pixels, cell, pixel, rows, modifiers)
}

pub(super) fn validate_history(history: &TerminalHistory) -> Result<()> {
    corvid_protocol::history::validate_history(history).map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use corvid_protocol::wire::TerminalExitStatus;

    use super::*;

    fn loc(ws: &str, tab: &str, pane: &str) -> ViewSelection {
        ViewSelection {
            workspace_id: ws.into(),
            tab_id: tab.into(),
            pane_id: pane.into(),
        }
    }

    #[test]
    fn inventory_tracks_exit_status_and_running_terminals_across_panes_tabs_and_workspaces() {
        let exited = TerminalExitStatus {
            exit_code: 7,
            signal: Some("SIGTERM".into()),
        };
        let inv = Inventory {
            terminals: vec![
                TerminalState {
                    terminal_id: "term-live".into(),
                    location: Some(loc("w1", "t1", "p1")),
                    ..Default::default()
                },
                TerminalState {
                    terminal_id: "term-mix-live".into(),
                    location: Some(loc("w1", "t2", "p2")),
                    ..Default::default()
                },
                TerminalState {
                    terminal_id: "term-mix-exited".into(),
                    location: Some(loc("w1", "t2", "p3")),
                    exit_status: Some(exited.clone()),
                    ..Default::default()
                },
                TerminalState {
                    terminal_id: "term-other-exited".into(),
                    location: Some(loc("w2", "t3", "p4")),
                    exit_status: Some(TerminalExitStatus {
                        exit_code: 2,
                        signal: None,
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(inv.exit_status(&loc("w1", "t1", "p1")), None);
        assert_eq!(inv.exit_status(&loc("w1", "t2", "p3")), Some(&exited));
        assert_eq!(inv.exit_status(&loc("w1", "t1", "missing")), None);

        assert_eq!(inv.tab_exit_status("w1", "t1"), None);
        assert_eq!(inv.tab_exit_status("w1", "t2"), Some(&exited));

        assert!(inv.has_running_terminal_in_pane(&loc("w1", "t1", "p1")));
        assert!(!inv.has_running_terminal_in_pane(&loc("w1", "t2", "p3")));
        assert!(!inv.has_running_terminal_in_pane(&loc("w1", "t1", "empty")));

        assert!(inv.has_running_terminal_in_tab("w1", "t1"));
        assert!(inv.has_running_terminal_in_tab("w1", "t2"));
        assert!(!inv.has_running_terminal_in_tab("w2", "t3"));

        assert!(inv.has_running_terminal_in_workspace("w1"));
        assert!(!inv.has_running_terminal_in_workspace("w2"));
    }
}
