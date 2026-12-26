use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use corvid_extension_host::{
    CapabilityBoundary, PermissionTargetScope, PluginManifest, PluginPermission, PluginTrust,
};
pub use corvid_hub::dto::{
    ExecutionContextEntrySummary, HostConnection, HostInfo, HubEvent, HubTopic, ProgramPhase,
    ProgramResumeSummary, ProgramStatusSummary, ProgramWaitKind, ReportedDirectorySummary,
    TerminalInfo, TerminalKey, TerminalNotificationActionSummary,
    TerminalNotificationObservationSummary, TerminalTarget, UserVarSummary,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusTarget {
    pub host_id: Uuid,
    pub remote_epoch: Uuid,
    pub terminal_id: Option<Uuid>,
    pub pane_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceCall {
    pub call_id: String,
    pub caller_plugin_id: String,
    pub service_id: String,
    pub method: String,
    pub payload_json: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEvent {
    pub service_id: String,
    pub topic: String,
    pub payload_json: Vec<u8>,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommand {
    pub id: String,
    pub title: String,
    pub action_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneLaunchTarget {
    #[default]
    NewTab,
    SplitHorizontal,
    SplitVertical,
    SplitHorizontalBefore,
    SplitVerticalBefore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLaunchRequest {
    pub label: String,
    pub argv: Vec<String>,
    pub target: PaneLaunchTarget,
    #[serde(default)]
    pub host_id: Option<Uuid>,
    #[serde(default)]
    pub workspace_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreSessionMode {
    Inspect,
    Resume,
    Retry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSessionRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub pane_id: Option<String>,
    pub mode: RestoreSessionMode,
    #[serde(default)]
    pub host_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
    #[serde(default)]
    pub body: Vec<u8>,
    #[serde(default)]
    pub timeout_ms: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u32,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReadFileRequest {
    pub workspace_id: Uuid,
    pub relative_path: String,
    pub max_bytes: Option<u32>,
    pub offset: Option<u64>,
    #[serde(default)]
    pub host_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReadFileResponse {
    pub content: Vec<u8>,
    pub truncated: bool,
    pub total_bytes: u64,
    pub is_binary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceListDirResponse {
    pub entries: Vec<WorkspaceDirEntry>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitQueryRequest {
    pub workspace_id: Uuid,
    pub op: String,
    pub args: Vec<String>,
    pub max_bytes: Option<u32>,
    #[serde(default)]
    pub host_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitQueryResponse {
    pub stdout: Vec<u8>,
    pub truncated: bool,
    pub exit_code: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceScmQueryRequest {
    pub workspace_id: Uuid,
    pub op: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub pr_number: Option<u64>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub max_bytes: Option<u32>,
    #[serde(default)]
    pub host_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceScmQueryResponse {
    pub stdout: Vec<u8>,
    pub truncated: bool,
    pub exit_code: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginNotificationAction {
    FocusTerminal(FocusTarget),
    InvokeAction { action_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotification {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub sound: bool,
    pub action: Option<PluginNotificationAction>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    ActionInvoked {
        action_id: String,
    },
    Retire,
    ServiceCall(ServiceCall),
    ServiceEvent(ServiceEvent),
    ServiceProviderChanged {
        service_id: String,
        available: bool,
        provider_plugin_id: Option<String>,
        host_id: Option<Uuid>,
    },
    HubEvents(Vec<HubEvent>),
    Pane(crate::pane::PaneHostEvent),
}
