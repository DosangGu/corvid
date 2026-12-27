use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CODE_GUIDE_PLUGIN_ID: &str = "corvid.code-guide";
pub const CODE_GUIDE_SERVICE_ID: &str = "code.guide.v1";

pub const TOPIC_SESSION_UPDATED: &str = "guide.session_updated";
pub const TOPIC_SPOTLIGHT_CHANGED: &str = "guide.spotlight_changed";
pub const TOPIC_QUESTIONS_UPDATED: &str = "guide.questions_updated";
pub const TOPIC_REQUEST_UPDATED: &str = "guide.request_updated";

pub const MAX_SESSIONS: usize = 16;
pub const MAX_STEPS_PER_SESSION: usize = 64;
pub const MAX_ANNOTATIONS_PER_STEP: usize = 32;
pub const MAX_MARKDOWN_BYTES_PER_STEP: usize = 32 * 1024;
pub const MAX_SESSION_JSON_BYTES: usize = 512 * 1024;
pub const MAX_QUESTIONS_PER_SESSION: usize = 64;
pub const ANCHOR_SNAP_WINDOW_LINES: u32 = 30;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadingScope {
    Files {
        paths: Vec<String>,
    },
    Topic {
        query: String,
    },
    GitDiff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_ref: Option<String>,
    },
    PullRequest {
        number: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingRequest {
    pub workspace_id: Uuid,
    pub scope: ReadingScope,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pane_id: Option<Uuid>,
    pub updated_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodePointer {
    pub relative_path: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub drifted: bool,
    #[serde(default)]
    pub snap_delta: i32,
    #[serde(default)]
    pub file_modified: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalloutKind {
    #[default]
    Note,
    Tip,
    Warning,
    Question,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeCallout {
    pub id: String,
    pub relative_path: String,
    pub line: u32,
    #[serde(default)]
    pub kind: CalloutKind,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_text: Option<String>,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkthroughStep {
    pub id: String,
    pub order: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter: Option<String>,
    pub title: String,
    pub markdown: String,
    pub primary_target: CodePointer,
    #[serde(default)]
    pub secondary_targets: Vec<CodePointer>,
    #[serde(default)]
    pub callouts: Vec<CodeCallout>,
    #[serde(default)]
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSpotlight {
    pub session_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_pane_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub target: CodePointer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default)]
    pub dim_surrounding: bool,
    pub updated_unix_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserReadingContext {
    pub workspace_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_end_line: Option<u32>,
    #[serde(default)]
    pub following_agent: bool,
    pub updated_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestionPin {
    pub id: String,
    pub session_id: Uuid,
    pub relative_path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default)]
    pub resolved: bool,
    pub created_unix_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingSession {
    pub session_id: Uuid,
    pub workspace_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_pane_id: Option<Uuid>,
    pub title: String,
    pub scope: ReadingScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub steps: Vec<WalkthroughStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spotlight: Option<CodeSpotlight>,
    #[serde(default)]
    pub questions: Vec<UserQuestionPin>,
    pub updated_unix_ms: u64,
}

// --- RPC Payloads ---

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetReadingRequestPayload {
    pub workspace_id: Uuid,
    pub scope: ReadingScope,
    pub instruction: String,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub agent_pane_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceQuery {
    pub workspace_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionQuery {
    pub session_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWalkthroughPayload {
    pub workspace_id: Uuid,
    #[serde(default)]
    pub source_pane_id: Option<Uuid>,
    pub title: String,
    pub scope: ReadingScope,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub steps: Vec<WalkthroughStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertStepPayload {
    pub session_id: Uuid,
    pub step: WalkthroughStep,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusCodePayload {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub workspace_id: Option<Uuid>,
    #[serde(default)]
    pub source_pane_id: Option<Uuid>,
    #[serde(default)]
    pub step_id: Option<String>,
    pub target: CodePointer,
    #[serde(default)]
    pub explanation: Option<String>,
    #[serde(default)]
    pub dim_surrounding: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddUserQuestionPayload {
    pub session_id: Uuid,
    pub relative_path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveUserQuestionPayload {
    pub session_id: Uuid,
    pub question_id: String,
    #[serde(default)]
    pub answer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetStepCompletedPayload {
    pub session_id: Uuid,
    pub step_id: String,
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<ReadingSession>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionListResponse {
    pub questions: Vec<UserQuestionPin>,
}
