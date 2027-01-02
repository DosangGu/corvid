//! Two-axis plugin permission model (`PermissionTargetScope` x
//! `CapabilityBoundary`) and locked capability exclusions.
//!
//! Forbidden operations (`pty.write`, `agent.approve`, `terminal.spawn`, raw
//! PTY byte streams, `OSC7577_TOKEN`, and direct daemon sockets) are excluded
//! from `PluginPermission` and the wire protocol at every trust tier.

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
    #[serde(rename = "read.terminals")]
    ReadTerminals,
    #[serde(rename = "read.user_vars")]
    ReadUserVars,
    #[serde(rename = "read.terminal_process")]
    ReadTerminalProcess,
    #[serde(rename = "action.focus")]
    ActionFocus,
    #[serde(rename = "action.launch_pane")]
    ActionLaunchPane,
    #[serde(rename = "action.restore_session")]
    ActionRestoreSession,
    #[serde(rename = "action.register_resume")]
    ActionRegisterResume,
    #[serde(rename = "read.workspace_files")]
    ReadWorkspaceFiles,
    #[serde(rename = "read.workspace_git")]
    ReadWorkspaceGit,
    #[serde(rename = "write.pr_comment")]
    WritePrComment,
    #[serde(rename = "storage.private")]
    StoragePrivate,
    #[serde(rename = "net.http")]
    NetHttp,
    #[serde(rename = "service.provide")]
    ServiceProvide,
    #[serde(rename = "service.consume")]
    ServiceConsume,
    #[serde(rename = "ui.settings")]
    UiSettings,
    #[serde(rename = "ui.commands")]
    UiCommands,
    #[serde(rename = "ui.surface")]
    UiSurface,
    #[serde(rename = "ui.pane")]
    UiPane,
    #[serde(rename = "ui.notifications")]
    UiNotifications,
}

/// Target granularity axis describing which Corvid execution scope a permission
/// operates on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTargetScope {
    /// Targets a single workspace / project subtree.
    Workspace,
    /// Targets a single daemon instance (`host_id`), e.g. terminal/session operations.
    Daemon,
    /// Aggregates across all authorized daemons known to the Desktop Hub.
    HostSet,
    /// Local plugin-owned UI, storage, network, or IPC without a Corvid target scope.
    None,
}

/// Capability side-effect boundary axis describing the risk/effect class of a permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityBoundary {
    /// Reads Corvid or mediated workspace metadata without side effects.
    ReadOnly,
    /// Mutates Corvid runtime state, focus, or workspaces.
    Mutating,
    /// Performs mediated outbound HTTP or cross-plugin service calls.
    ExternalIo,
    /// Reads/writes plugin-private state or host-rendered plugin UI chrome.
    LocalState,
}

impl PluginPermission {
    /// Exhaustive list of all defined permissions.
    pub const ALL: &'static [Self] = &[
        Self::ReadHosts,
        Self::ReadTerminals,
        Self::ReadUserVars,
        Self::ReadTerminalProcess,
        Self::ActionFocus,
        Self::ActionLaunchPane,
        Self::ActionRestoreSession,
        Self::ActionRegisterResume,
        Self::ReadWorkspaceFiles,
        Self::ReadWorkspaceGit,
        Self::WritePrComment,
        Self::StoragePrivate,
        Self::NetHttp,
        Self::ServiceProvide,
        Self::ServiceConsume,
        Self::UiSettings,
        Self::UiCommands,
        Self::UiSurface,
        Self::UiPane,
        Self::UiNotifications,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadHosts => "read.hosts",
            Self::ReadTerminals => "read.terminals",
            Self::ReadUserVars => "read.user_vars",
            Self::ReadTerminalProcess => "read.terminal_process",
            Self::ActionFocus => "action.focus",
            Self::ActionLaunchPane => "action.launch_pane",
            Self::ActionRestoreSession => "action.restore_session",
            Self::ActionRegisterResume => "action.register_resume",
            Self::ReadWorkspaceFiles => "read.workspace_files",
            Self::ReadWorkspaceGit => "read.workspace_git",
            Self::WritePrComment => "write.pr_comment",
            Self::StoragePrivate => "storage.private",
            Self::NetHttp => "net.http",
            Self::ServiceProvide => "service.provide",
            Self::ServiceConsume => "service.consume",
            Self::UiSettings => "ui.settings",
            Self::UiCommands => "ui.commands",
            Self::UiSurface => "ui.surface",
            Self::UiPane => "ui.pane",
            Self::UiNotifications => "ui.notifications",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read.hosts" => Some(Self::ReadHosts),
            "read.terminals" => Some(Self::ReadTerminals),
            "read.user_vars" => Some(Self::ReadUserVars),
            "read.terminal_process" => Some(Self::ReadTerminalProcess),
            "action.focus" => Some(Self::ActionFocus),
            "action.launch_pane" => Some(Self::ActionLaunchPane),
            "action.restore_session" => Some(Self::ActionRestoreSession),
            "action.register_resume" => Some(Self::ActionRegisterResume),
            "read.workspace_files" => Some(Self::ReadWorkspaceFiles),
            "read.workspace_git" => Some(Self::ReadWorkspaceGit),
            "write.pr_comment" => Some(Self::WritePrComment),
            "storage.private" => Some(Self::StoragePrivate),
            "net.http" => Some(Self::NetHttp),
            "service.provide" => Some(Self::ServiceProvide),
            "service.consume" => Some(Self::ServiceConsume),
            "ui.settings" => Some(Self::UiSettings),
            "ui.commands" => Some(Self::UiCommands),
            "ui.surface" => Some(Self::UiSurface),
            "ui.pane" => Some(Self::UiPane),
            "ui.notifications" => Some(Self::UiNotifications),
            _ => None,
        }
    }

    /// Returns the target scope axis for this permission.
    pub const fn target_scope(self) -> PermissionTargetScope {
        match self {
            Self::ReadHosts
            | Self::ReadTerminals
            | Self::ReadUserVars
            | Self::ReadTerminalProcess => PermissionTargetScope::HostSet,
            Self::ActionFocus
            | Self::ActionLaunchPane
            | Self::ActionRestoreSession
            | Self::ActionRegisterResume => PermissionTargetScope::Daemon,
            Self::ReadWorkspaceFiles | Self::ReadWorkspaceGit | Self::WritePrComment => {
                PermissionTargetScope::Workspace
            }
            Self::StoragePrivate
            | Self::NetHttp
            | Self::ServiceProvide
            | Self::ServiceConsume
            | Self::UiSettings
            | Self::UiCommands
            | Self::UiSurface
            | Self::UiPane
            | Self::UiNotifications => PermissionTargetScope::None,
        }
    }

    /// Returns the capability boundary axis for this permission.
    pub const fn capability_boundary(self) -> CapabilityBoundary {
        match self {
            Self::ReadHosts
            | Self::ReadTerminals
            | Self::ReadUserVars
            | Self::ReadTerminalProcess
            | Self::ReadWorkspaceFiles
            | Self::ReadWorkspaceGit => CapabilityBoundary::ReadOnly,
            Self::ActionFocus
            | Self::ActionLaunchPane
            | Self::ActionRestoreSession
            | Self::ActionRegisterResume
            | Self::WritePrComment => CapabilityBoundary::Mutating,
            Self::NetHttp | Self::ServiceProvide | Self::ServiceConsume => {
                CapabilityBoundary::ExternalIo
            }
            Self::StoragePrivate
            | Self::UiSettings
            | Self::UiCommands
            | Self::UiSurface
            | Self::UiPane
            | Self::UiNotifications => CapabilityBoundary::LocalState,
        }
    }

    /// Whether user-configured grant scoping (`allowed_hosts` / `allowed_workspaces`) applies.
    pub const fn supports_grant_scoping(self) -> bool {
        !matches!(self.target_scope(), PermissionTargetScope::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_two_axis_classification_is_complete_and_consistent() {
        for &perm in PluginPermission::ALL {
            assert_eq!(PluginPermission::parse(perm.as_str()), Some(perm));
            let has_scope = perm.target_scope() != PermissionTargetScope::None;
            assert_eq!(perm.supports_grant_scoping(), has_scope);
        }

        assert_eq!(
            PluginPermission::ReadHosts.target_scope(),
            PermissionTargetScope::HostSet
        );
        assert_eq!(
            PluginPermission::ReadHosts.capability_boundary(),
            CapabilityBoundary::ReadOnly
        );
        assert_eq!(
            PluginPermission::ActionFocus.target_scope(),
            PermissionTargetScope::Daemon
        );
        assert_eq!(
            PluginPermission::ActionFocus.capability_boundary(),
            CapabilityBoundary::Mutating
        );
        assert_eq!(
            PluginPermission::ReadWorkspaceFiles.target_scope(),
            PermissionTargetScope::Workspace
        );
        assert_eq!(
            PluginPermission::WritePrComment.target_scope(),
            PermissionTargetScope::Workspace
        );
        assert_eq!(
            PluginPermission::WritePrComment.capability_boundary(),
            CapabilityBoundary::Mutating
        );
        assert_eq!(
            PluginPermission::NetHttp.target_scope(),
            PermissionTargetScope::None
        );
        assert_eq!(
            PluginPermission::NetHttp.capability_boundary(),
            CapabilityBoundary::ExternalIo
        );
        assert_eq!(
            PluginPermission::StoragePrivate.capability_boundary(),
            CapabilityBoundary::LocalState
        );
    }
}
