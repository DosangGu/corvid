use serde::{Deserialize, Serialize};

/// Bounded capability permissions a plugin manifest may request.
///
/// Forbidden actions (`pty.write`, `agent.approve`, `terminal.spawn`) are
/// intentionally absent from this enum so manifests requesting them fail
/// deserialization immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PluginPermission {
    #[serde(rename = "read.hosts")]
    ReadHosts,
    #[serde(rename = "read.layout")]
    ReadLayout,
    #[serde(rename = "read.terminals")]
    ReadTerminals,
    #[serde(rename = "read.terminal_status")]
    ReadTerminalStatus,
    #[serde(rename = "read.user_vars")]
    ReadUserVars,
    #[serde(rename = "read.agents")]
    ReadAgents,
    #[serde(rename = "read.attention")]
    ReadAttention,
    #[serde(rename = "action.focus")]
    ActionFocus,
    #[serde(rename = "action.ack_attention")]
    ActionAckAttention,
    #[serde(rename = "action.reconnect")]
    ActionReconnect,
    #[serde(rename = "action.pair")]
    ActionPair,
    #[serde(rename = "action.launch_pane")]
    ActionLaunchPane,
    #[serde(rename = "action.restore_session")]
    ActionRestoreSession,
    #[serde(rename = "read.workspace_files")]
    ReadWorkspaceFiles,
    #[serde(rename = "read.workspace_git")]
    ReadWorkspaceGit,
    #[serde(rename = "scm.pr.read")]
    ScmPrRead,
    /// High-trust PR write permission (e.g. posting review comments via `gh`).
    /// Granted at install/enable time; `ScmPrQueryRequest::confirmed` is a
    /// plugin-side acknowledgement safety latch, not an interactive host prompt.
    #[serde(rename = "scm.pr.write")]
    ScmPrWrite,
    #[serde(rename = "storage.private")]
    StoragePrivate,
    #[serde(rename = "net.http")]
    NetHttp,
    #[serde(rename = "service.provide")]
    ServiceProvide,
    #[serde(rename = "service.consume")]
    ServiceConsume,
    #[serde(rename = "ui.toolbar")]
    UiToolbar,
    #[serde(rename = "ui.settings")]
    UiSettings,
    #[serde(rename = "ui.commands")]
    UiCommands,
    #[serde(rename = "ui.surface")]
    UiSurface,
}

impl PluginPermission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadHosts => "read.hosts",
            Self::ReadLayout => "read.layout",
            Self::ReadTerminals => "read.terminals",
            Self::ReadTerminalStatus => "read.terminal_status",
            Self::ReadUserVars => "read.user_vars",
            Self::ReadAgents => "read.agents",
            Self::ReadAttention => "read.attention",
            Self::ActionFocus => "action.focus",
            Self::ActionAckAttention => "action.ack_attention",
            Self::ActionReconnect => "action.reconnect",
            Self::ActionPair => "action.pair",
            Self::ActionLaunchPane => "action.launch_pane",
            Self::ActionRestoreSession => "action.restore_session",
            Self::ReadWorkspaceFiles => "read.workspace_files",
            Self::ReadWorkspaceGit => "read.workspace_git",
            Self::ScmPrRead => "scm.pr.read",
            Self::ScmPrWrite => "scm.pr.write",
            Self::StoragePrivate => "storage.private",
            Self::NetHttp => "net.http",
            Self::ServiceProvide => "service.provide",
            Self::ServiceConsume => "service.consume",
            Self::UiToolbar => "ui.toolbar",
            Self::UiSettings => "ui.settings",
            Self::UiCommands => "ui.commands",
            Self::UiSurface => "ui.surface",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read.hosts" => Some(Self::ReadHosts),
            "read.layout" => Some(Self::ReadLayout),
            "read.terminals" => Some(Self::ReadTerminals),
            "read.terminal_status" => Some(Self::ReadTerminalStatus),
            "read.user_vars" => Some(Self::ReadUserVars),
            "read.agents" => Some(Self::ReadAgents),
            "read.attention" => Some(Self::ReadAttention),
            "action.focus" => Some(Self::ActionFocus),
            "action.ack_attention" => Some(Self::ActionAckAttention),
            "action.reconnect" => Some(Self::ActionReconnect),
            "action.pair" => Some(Self::ActionPair),
            "action.launch_pane" => Some(Self::ActionLaunchPane),
            "action.restore_session" => Some(Self::ActionRestoreSession),
            "read.workspace_files" => Some(Self::ReadWorkspaceFiles),
            "read.workspace_git" => Some(Self::ReadWorkspaceGit),
            "scm.pr.read" => Some(Self::ScmPrRead),
            "scm.pr.write" => Some(Self::ScmPrWrite),
            "storage.private" => Some(Self::StoragePrivate),
            "net.http" => Some(Self::NetHttp),
            "service.provide" => Some(Self::ServiceProvide),
            "service.consume" => Some(Self::ServiceConsume),
            "ui.toolbar" => Some(Self::UiToolbar),
            "ui.settings" => Some(Self::UiSettings),
            "ui.commands" => Some(Self::UiCommands),
            "ui.surface" => Some(Self::UiSurface),
            _ => None,
        }
    }
}
