use std::num::NonZeroU16;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};
#[cfg(windows)]
use corvid_client::WslDistribution;
use corvid_client::view_state::{SavedView, Target as SavedTarget};
use corvid_client::{ControlEndpoint, RemoteHost, SshAlias};
use corvid_presentation::desktop_focus::FocusReply;
use corvid_protocol::snapshot::SynchronizedSnapshot;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AgentInfo, ClientState, TerminalHistory, TerminalState, ViewSelection, Viewport, WheelEncoding,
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
    Agent {
        endpoint: ControlEndpoint,
        run: corvid_protocol::wire::PresentedRunKey,
    },
    ResumeAgents {
        view: ViewSelection,
        host_id: String,
        pane_only: bool,
        automatic_epoch: Option<String>,
        mode: Option<corvid_protocol::wire::AgentRestoreMode>,
    },
    Default,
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
    pub agents: Vec<AgentInfo>,
    pub clients: Vec<ClientState>,
    pub attention: Vec<corvid_protocol::wire::AttentionState>,
    pub hub_snapshot: Option<corvid_hub::HostSnapshot>,
}

impl Inventory {
    pub fn program_status(
        &self,
        selection: &ViewSelection,
    ) -> Option<&corvid_protocol::wire::ProgramStatus> {
        self.terminals
            .iter()
            .find(|terminal| terminal.location.as_ref() == Some(selection))?
            .program_status
            .as_ref()
    }

    pub fn pending_input_at(&self, selection: &ViewSelection) -> bool {
        self.agents.iter().any(|agent| {
            agent.terminal_available
                && agent.badge == corvid_protocol::wire::AgentBadge::NeedsInput as i32
                && agent.location.as_ref() == Some(selection)
        })
    }

    pub(crate) fn read(state: &SynchronizedSnapshot) -> Self {
        let mut inventory = Self::default();
        for entity in state.snapshot().entities() {
            match &entity.body {
                Some(EntityBody::Workspace(workspace)) => {
                    inventory.workspaces.push(workspace.clone())
                }
                Some(EntityBody::Terminal(terminal)) => inventory.terminals.push(terminal.clone()),
                Some(EntityBody::Agent(agent)) if agent.parent_run_id.is_none() => {
                    inventory.agents.extend(agent.summary.clone());
                }
                Some(EntityBody::Client(client)) => inventory.clients.push(client.clone()),
                Some(EntityBody::Attention(attention)) => {
                    inventory.attention.push(attention.clone());
                }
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
}

#[derive(Clone)]
pub struct Ui {
    pub restore_supported: bool,
    pub recovery_supported: bool,
    pub restore_results: Vec<corvid_protocol::wire::PaneRestoreResult>,
    pub restore_unavailable: bool,
    pub naming_supported: bool,
    pub split_target_supported: bool,
    pub create_view_agent_supported: bool,
    pub create_view_launch_supported: bool,
    pub command_history_supported: bool,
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
    pub close_supported: bool,
    pub restart_supported: bool,
    pub reorder_supported: bool,
    pub tab_preview_supported: bool,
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
            naming_supported: false,
            split_target_supported: false,
            create_view_agent_supported: false,
            create_view_launch_supported: false,
            command_history_supported: false,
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
            close_supported: false,
            restart_supported: false,
            reorder_supported: false,
            tab_preview_supported: false,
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
        self.can_write() && self.close_supported && !self.changing
    }

    pub fn can_restart(&self) -> bool {
        self.can_write() && self.restart_supported && !self.changing && !self.direct_mode
    }

    pub fn can_reorder_tabs(&self) -> bool {
        self.can_write() && self.reorder_supported && self.inventory_ready && !self.changing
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

pub struct DeckActivation {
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
