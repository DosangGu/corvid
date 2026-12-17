use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::state::{
    HostConnectionState, HostRecord, HubAttentionKey, HubAttentionRecord, HubTerminalKey,
    HubTerminalRecord, HubTerminalTarget,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnection {
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

impl From<HostConnectionState> for HostConnection {
    fn from(value: HostConnectionState) -> Self {
        match value {
            HostConnectionState::Connecting => Self::Connecting,
            HostConnectionState::Ready => Self::Ready,
            HostConnectionState::Offline => Self::Offline,
            HostConnectionState::Incompatible => Self::Incompatible,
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
    fn from_wire_i32(value: i32) -> Self {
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
    Attention,
    Terminals,
}

impl From<HubTopic> for corvid_protocol::wire::HubTopic {
    fn from(topic: HubTopic) -> Self {
        match topic {
            HubTopic::Hosts => Self::Hosts,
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
    pub arg_count: u32,
    pub osc_7577: bool,
}

impl From<corvid_protocol::wire::ProgramResumeInfo> for ProgramResumeSummary {
    fn from(value: corvid_protocol::wire::ProgramResumeInfo) -> Self {
        Self {
            program: value.program,
            cwd: value.cwd,
            reported_unix_secs: value.reported_unix_secs,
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

impl From<HubTerminalKey> for TerminalKey {
    fn from(value: HubTerminalKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            pane_id: value.pane_id,
        }
    }
}

impl From<TerminalKey> for HubTerminalKey {
    fn from(value: TerminalKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            pane_id: value.pane_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TerminalTarget {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
}

impl From<HubTerminalTarget> for TerminalTarget {
    fn from(value: HubTerminalTarget) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            terminal_id: value.terminal_id,
        }
    }
}

impl From<TerminalTarget> for HubTerminalTarget {
    fn from(value: TerminalTarget) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            terminal_id: value.terminal_id,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_observed_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_observed_unix_ms: Option<u64>,
    #[serde(default)]
    pub response_pending: bool,
}

impl From<HubTerminalRecord> for TerminalInfo {
    fn from(value: HubTerminalRecord) -> Self {
        Self {
            key: TerminalKey::from(value.key),
            workspace_id: value.workspace_id,
            tab_id: value.tab_id,
            terminal_id: value.terminal_id,
            pane_title: value.pane_title,
            is_live: value.is_live,
            program_status: value.program_status.map(ProgramStatusSummary::from),
            program_resume: value.program_resume.map(ProgramResumeSummary::from),
            reported_directory: value.reported_directory.map(ReportedDirectorySummary::from),
            execution_context: value
                .execution_context
                .map(|ctx| {
                    ctx.entries
                        .into_iter()
                        .map(ExecutionContextEntrySummary::from)
                        .collect::<Vec<ExecutionContextEntrySummary>>()
                })
                .unwrap_or_default(),
            user_vars: value
                .user_vars
                .into_iter()
                .map(UserVarSummary::from)
                .collect::<Vec<UserVarSummary>>(),
            program_observed_unix_ms: value.program_observed_unix_ms,
            response_observed_unix_ms: value.response_observed_unix_ms,
            response_pending: value.response_pending,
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

impl From<HostRecord> for HostInfo {
    fn from(value: HostRecord) -> Self {
        Self {
            host_id: value.host_id,
            label: value.label,
            epoch: value.epoch,
            sequence: value.sequence,
            connection: HostConnection::from(value.connection),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttentionKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
    pub attention_id: String,
}

impl From<HubAttentionKey> for AttentionKey {
    fn from(value: HubAttentionKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            terminal_id: value.terminal_id,
            attention_id: value.attention_id,
        }
    }
}

impl From<AttentionKey> for HubAttentionKey {
    fn from(value: AttentionKey) -> Self {
        Self {
            host_id: value.host_id,
            epoch: value.epoch,
            terminal_id: value.terminal_id,
            attention_id: value.attention_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionInfo {
    pub key: AttentionKey,
    pub reason: AttentionReason,
    pub created_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    pub session_title: Option<String>,
    pub acknowledged: bool,
}

impl From<HubAttentionRecord> for AttentionInfo {
    fn from(value: HubAttentionRecord) -> Self {
        Self {
            key: AttentionKey::from(value.key),
            reason: AttentionReason::from_wire_i32(value.reason),
            created_unix_ms: value.created_unix_ms,
            app_id: value.app_id,
            session_title: value.session_title,
            acknowledged: value.acknowledged,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum HubEvent {
    HostStateChanged(HostInfo),
    AttentionAdded(AttentionInfo),
    AttentionRemoved { key: AttentionKey },
    TerminalUpserted(TerminalInfo),
    TerminalRemoved { key: TerminalKey },
}

impl From<crate::state::HubEvent> for HubEvent {
    fn from(value: crate::state::HubEvent) -> Self {
        match value {
            crate::state::HubEvent::HostStateChanged(host) => {
                Self::HostStateChanged(HostInfo::from(host))
            }
            crate::state::HubEvent::AttentionAdded(att) => {
                Self::AttentionAdded(AttentionInfo::from(att))
            }
            crate::state::HubEvent::AttentionRemoved(key) => Self::AttentionRemoved {
                key: AttentionKey::from(key),
            },
            crate::state::HubEvent::TerminalUpserted(term) => {
                Self::TerminalUpserted(TerminalInfo::from(term))
            }
            crate::state::HubEvent::TerminalRemoved(key) => Self::TerminalRemoved {
                key: TerminalKey::from(key),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_hub_events_and_round_trips_json() {
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();

        let host_event = HubEvent::from(crate::state::HubEvent::HostStateChanged(HostRecord {
            host_id,
            label: "local".to_owned(),
            epoch: Some(epoch),
            sequence: 7,
            connection: HostConnectionState::Ready,
        }));
        let host_json = serde_json::to_string(&host_event).unwrap();
        assert_eq!(
            serde_json::from_str::<HubEvent>(&host_json).unwrap(),
            host_event
        );

        let term_event = HubEvent::from(crate::state::HubEvent::TerminalUpserted(
            HubTerminalRecord {
                key: HubTerminalKey {
                    host_id,
                    epoch,
                    pane_id,
                },
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                terminal_id: Some(terminal_id),
                pane_title: Some("shell".to_owned()),
                is_live: true,
                program_status: Some(corvid_protocol::wire::ProgramStatus {
                    phase: 2,
                    wait_kind: 1,
                    progress: Some(50),
                    app: "codex".to_owned(),
                    title: "Running".to_owned(),
                    message: "Working".to_owned(),
                    osc_7501: true,
                    session_id: Some("sess-1".to_owned()),
                }),
                program_resume: Some(corvid_protocol::wire::ProgramResumeInfo {
                    program: "codex".to_owned(),
                    cwd: Some("/tmp".to_owned()),
                    reported_unix_secs: 100,
                    arg_count: 1,
                    osc_7577: true,
                }),
                reported_directory: Some(corvid_protocol::wire::ReportedDirectory {
                    host: None,
                    path: "/tmp".to_owned(),
                }),
                execution_context: Some(corvid_protocol::wire::ExecutionContext {
                    entries: vec![corvid_protocol::wire::ExecutionContextEntry {
                        id: "ctx-1".to_owned(),
                        kind: "local".to_owned(),
                        user: Some("user".to_owned()),
                        host: None,
                        container: None,
                    }],
                }),
                user_vars: vec![corvid_protocol::wire::UserVar {
                    key: "k".to_owned(),
                    value: "v".to_owned(),
                }],
                program_observed_unix_ms: Some(123),
                response_observed_unix_ms: Some(456),
                response_pending: false,
            },
        ));
        let term_json = serde_json::to_string(&term_event).unwrap();
        assert_eq!(
            serde_json::from_str::<HubEvent>(&term_json).unwrap(),
            term_event
        );

        let att_event =
            HubEvent::from(crate::state::HubEvent::AttentionAdded(HubAttentionRecord {
                key: HubAttentionKey {
                    host_id,
                    epoch,
                    terminal_id,
                    attention_id: "att-1".to_owned(),
                },
                reason: 1,
                created_unix_ms: 999,
                app_id: Some("codex".to_owned()),
                session_title: Some("review".to_owned()),
                acknowledged: false,
            }));
        let att_json = serde_json::to_string(&att_event).unwrap();
        assert_eq!(
            serde_json::from_str::<HubEvent>(&att_json).unwrap(),
            att_event
        );

        let removed_att =
            HubEvent::from(crate::state::HubEvent::AttentionRemoved(HubAttentionKey {
                host_id,
                epoch,
                terminal_id,
                attention_id: "att-1".to_owned(),
            }));
        let removed_att_json = serde_json::to_string(&removed_att).unwrap();
        assert_eq!(
            serde_json::from_str::<HubEvent>(&removed_att_json).unwrap(),
            removed_att
        );

        let removed_term =
            HubEvent::from(crate::state::HubEvent::TerminalRemoved(HubTerminalKey {
                host_id,
                epoch,
                pane_id,
            }));
        let removed_term_json = serde_json::to_string(&removed_term).unwrap();
        assert_eq!(
            serde_json::from_str::<HubEvent>(&removed_term_json).unwrap(),
            removed_term
        );
    }
}
