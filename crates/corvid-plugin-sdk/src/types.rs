use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use corvid_extension_host::{PluginManifest, PluginPermission, PluginTrust};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnection {
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

impl From<corvid_hub::HostConnectionState> for HostConnection {
    fn from(value: corvid_hub::HostConnectionState) -> Self {
        match value {
            corvid_hub::HostConnectionState::Connecting => Self::Connecting,
            corvid_hub::HostConnectionState::Ready => Self::Ready,
            corvid_hub::HostConnectionState::Offline => Self::Offline,
            corvid_hub::HostConnectionState::Incompatible => Self::Incompatible,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentBadge {
    Unknown,
    Ended,
    NeedsInput,
    Working,
    Ready,
    ResponseObserved,
    Interrupted,
    Error,
}

impl AgentBadge {
    pub(crate) fn from_wire_i32(value: i32) -> Self {
        match value {
            2 => Self::Ended,
            3 => Self::NeedsInput,
            4 => Self::Working,
            5 => Self::Ready,
            6 => Self::ResponseObserved,
            7 => Self::Interrupted,
            8 => Self::Error,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    Unknown,
    Input,
    Response,
    Failure,
}

impl AttentionReason {
    pub(crate) fn from_wire_i32(value: i32) -> Self {
        match value {
            1 => Self::Input,
            2 => Self::Response,
            3 => Self::Failure,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubTopic {
    Hosts,
    Agents,
    Attention,
    Terminals,
}

impl From<HubTopic> for corvid_protocol::wire::HubTopic {
    fn from(topic: HubTopic) -> Self {
        match topic {
            HubTopic::Hosts => Self::Hosts,
            HubTopic::Agents => Self::Agents,
            HubTopic::Attention => Self::Attention,
            HubTopic::Terminals => Self::Terminals,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramPhase {
    Unspecified,
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl ProgramPhase {
    fn from_wire_i32(value: i32) -> Self {
        match value {
            1 => Self::Idle,
            2 => Self::Working,
            3 => Self::Blocked,
            4 => Self::Done,
            5 => Self::Error,
            _ => Self::Unspecified,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramWaitKind {
    Unspecified,
    Permission,
    Question,
    Auth,
}

impl ProgramWaitKind {
    fn from_wire_i32(value: i32) -> Self {
        match value {
            1 => Self::Permission,
            2 => Self::Question,
            3 => Self::Auth,
            _ => Self::Unspecified,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatusSummary {
    pub phase: ProgramPhase,
    pub wait_kind: ProgramWaitKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u32>,
    pub app: String,
    pub title: String,
    pub message: String,
    pub osc_7501: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl From<corvid_protocol::wire::ProgramStatus> for ProgramStatusSummary {
    fn from(value: corvid_protocol::wire::ProgramStatus) -> Self {
        Self {
            phase: ProgramPhase::from_wire_i32(value.phase),
            wait_kind: ProgramWaitKind::from_wire_i32(value.wait_kind),
            progress: value.progress,
            app: value.app,
            title: value.title,
            message: value.message,
            osc_7501: value.osc_7501,
            session_id: value.session_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramResumeSummary {
    pub program: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub reported_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub arg_count: u32,
    pub osc_7577: bool,
}

impl From<corvid_protocol::wire::ProgramResumeInfo> for ProgramResumeSummary {
    fn from(value: corvid_protocol::wire::ProgramResumeInfo) -> Self {
        Self {
            program: value.program,
            cwd: value.cwd,
            reported_unix_secs: value.reported_unix_secs,
            provider_id: value.provider_id,
            arg_count: value.arg_count,
            osc_7577: value.osc_7577,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedDirectorySummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
}

impl From<corvid_protocol::wire::ReportedDirectory> for ReportedDirectorySummary {
    fn from(value: corvid_protocol::wire::ReportedDirectory) -> Self {
        Self {
            host: value.host,
            path: value.path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionContextEntrySummary {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

impl From<corvid_protocol::wire::ExecutionContextEntry> for ExecutionContextEntrySummary {
    fn from(value: corvid_protocol::wire::ExecutionContextEntry) -> Self {
        Self {
            id: value.id,
            kind: value.kind,
            user: value.user,
            host: value.host,
            container: value.container,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserVarSummary {
    pub key: String,
    pub value: String,
}

impl From<corvid_protocol::wire::UserVar> for UserVarSummary {
    fn from(value: corvid_protocol::wire::UserVar) -> Self {
        Self {
            key: value.key,
            value: value.value,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TerminalKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub pane_id: Uuid,
}

impl From<corvid_hub::HubTerminalKey> for TerminalKey {
    fn from(value: corvid_hub::HubTerminalKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            pane_id: value.pane_id,
        }
    }
}

impl From<TerminalKey> for corvid_hub::HubTerminalKey {
    fn from(value: TerminalKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            pane_id: value.pane_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInfo {
    pub key: TerminalKey,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_title: Option<String>,
    pub is_live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_status: Option<ProgramStatusSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_resume: Option<ProgramResumeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_directory: Option<ReportedDirectorySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub execution_context: Vec<ExecutionContextEntrySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_vars: Vec<UserVarSummary>,
}

impl From<corvid_hub::HubTerminalRecord> for TerminalInfo {
    fn from(value: corvid_hub::HubTerminalRecord) -> Self {
        Self {
            key: value.key.into(),
            workspace_id: value.workspace_id,
            tab_id: value.tab_id,
            terminal_id: value.terminal_id,
            pane_title: value.pane_title,
            is_live: value.is_live,
            program_status: value.program_status.map(Into::into),
            program_resume: value.program_resume.map(Into::into),
            reported_directory: value.reported_directory.map(Into::into),
            execution_context: value
                .execution_context
                .map(|ctx| ctx.entries.into_iter().map(Into::into).collect())
                .unwrap_or_default(),
            user_vars: value.user_vars.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub host_id: Uuid,
    pub label: String,
    pub epoch: Option<Uuid>,
    pub sequence: u64,
    pub connection: HostConnection,
}

impl From<corvid_hub::HostRecord> for HostInfo {
    fn from(value: corvid_hub::HostRecord) -> Self {
        Self {
            host_id: value.host_id,
            label: value.label,
            epoch: value.epoch,
            sequence: value.sequence,
            connection: value.connection.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub agent_run_id: Uuid,
}

impl From<corvid_hub::HubAgentKey> for AgentKey {
    fn from(value: corvid_hub::HubAgentKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            agent_run_id: value.agent_run_id,
        }
    }
}

impl From<AgentKey> for corvid_hub::HubAgentKey {
    fn from(value: AgentKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            agent_run_id: value.agent_run_id,
        }
    }
}

fn normalize_provider_id(provider_id: Option<String>, provider: i32) -> String {
    if let Some(id) = provider_id.filter(|id| !id.is_empty()) {
        return id;
    }
    match provider {
        1 => "claude".to_owned(),
        2 => "codex".to_owned(),
        3 => "antigravity".to_owned(),
        _ => "terminal".to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub key: AgentKey,
    pub terminal_id: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub provider_id: String,
    pub badge: AgentBadge,
    pub pending_requests: u32,
    pub unverified_requests: u32,
    pub terminal_available: bool,
    pub session_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_resume: Option<ProgramResumeSummary>,
    pub last_observed_unix_ms: Option<u64>,
    pub response_observed_unix_ms: Option<u64>,
}

impl From<corvid_hub::HubAgentRecord> for AgentInfo {
    fn from(value: corvid_hub::HubAgentRecord) -> Self {
        Self {
            key: value.key.into(),
            terminal_id: value.terminal_id,
            workspace_id: value.workspace_id,
            tab_id: value.tab_id,
            pane_id: value.pane_id,
            provider_id: normalize_provider_id(value.provider_id, value.provider),
            badge: AgentBadge::from_wire_i32(value.badge),
            pending_requests: value.pending_requests,
            unverified_requests: value.unverified_requests,
            terminal_available: value.terminal_available,
            session_title: value.session_title,
            program_resume: value.program_resume.map(Into::into),
            last_observed_unix_ms: value.last_observed_unix_ms,
            response_observed_unix_ms: value.response_observed_unix_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttentionKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub agent_run_id: Uuid,
    pub attention_id: String,
}

impl From<corvid_hub::HubAttentionKey> for AttentionKey {
    fn from(value: corvid_hub::HubAttentionKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            agent_run_id: value.agent_run_id,
            attention_id: value.attention_id,
        }
    }
}

impl From<AttentionKey> for corvid_hub::HubAttentionKey {
    fn from(value: AttentionKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            agent_run_id: value.agent_run_id,
            attention_id: value.attention_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionInfo {
    pub key: AttentionKey,
    pub reason: AttentionReason,
    pub created_unix_ms: u64,
    pub provider_id: String,
    pub session_title: Option<String>,
    pub acknowledged: bool,
}

impl From<corvid_hub::HubAttentionRecord> for AttentionInfo {
    fn from(value: corvid_hub::HubAttentionRecord) -> Self {
        Self {
            key: value.key.into(),
            reason: AttentionReason::from_wire_i32(value.reason),
            created_unix_ms: value.created_unix_ms,
            provider_id: normalize_provider_id(value.provider_id, value.provider),
            session_title: value.session_title,
            acknowledged: value.acknowledged,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubEvent {
    HostStateChanged(HostInfo),
    AgentUpserted(AgentInfo),
    AgentRemoved { key: AgentKey },
    AttentionAdded(AttentionInfo),
    AttentionRemoved { key: AttentionKey },
    TerminalUpserted(TerminalInfo),
    TerminalRemoved { key: TerminalKey },
}

impl From<corvid_hub::HubEvent> for HubEvent {
    fn from(value: corvid_hub::HubEvent) -> Self {
        match value {
            corvid_hub::HubEvent::HostStateChanged(host) => Self::HostStateChanged(host.into()),
            corvid_hub::HubEvent::AgentUpserted(agent) => Self::AgentUpserted(agent.into()),
            corvid_hub::HubEvent::AgentRemoved(key) => Self::AgentRemoved { key: key.into() },
            corvid_hub::HubEvent::AttentionAdded(att) => Self::AttentionAdded(att.into()),
            corvid_hub::HubEvent::AttentionRemoved(key) => {
                Self::AttentionRemoved { key: key.into() }
            }
            corvid_hub::HubEvent::TerminalUpserted(term) => Self::TerminalUpserted(term.into()),
            corvid_hub::HubEvent::TerminalRemoved(key) => Self::TerminalRemoved { key: key.into() },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolbarItem {
    pub item_id: String,
    pub label: String,
    pub badge_count: u32,
    pub highlighted: bool,
    pub action_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusTarget {
    pub host_id: Uuid,
    pub remote_epoch: Uuid,
    pub agent_run_id: Option<Uuid>,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherItem {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub provider_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherPresentation {
    pub title: String,
    pub subtitle: Option<String>,
    pub leader_key: Option<String>,
    pub items: Vec<LauncherItem>,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitQueryResponse {
    pub stdout: Vec<u8>,
    pub truncated: bool,
    pub exit_code: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScmPrQueryRequest {
    pub workspace_id: Uuid,
    pub op: String,
    pub pr_number: Option<u32>,
    pub args: Vec<String>,
    pub body_text: Option<String>,
    pub confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScmPrQueryResponse {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvent {
    ActionInvoked {
        action_id: String,
    },
    OpenSurface {
        host_id: Option<Uuid>,
        controller_id: Option<Uuid>,
        register_desktop: bool,
    },
    Retire {
        controller_id: Option<Uuid>,
    },
    ServiceCall(ServiceCall),
    ServiceEvent(ServiceEvent),
    ServiceProviderChanged {
        service_id: String,
        available: bool,
        provider_plugin_id: Option<String>,
    },
    HubEvents(Vec<HubEvent>),
}
