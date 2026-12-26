use corvid_code_guide::protocol::{
    AddUserQuestionPayload, CODE_GUIDE_SERVICE_ID, CodeSpotlight, ReadingScope, ReadingSession,
    SetReadingRequestPayload, SetStepCompletedPayload, UserQuestionPin, UserReadingContext,
    WalkthroughStep,
};
use corvid_code_guide::scm::{
    CiRollupStatus, PrCheckItem, PrChecksResponse, PrDiffResponse, PrListQuery, PrListResponse,
    PrNumberQuery, PullRequestSummary, SCM_PR_SERVICE_ID, ScmCapabilitiesResponse,
};
use corvid_plugin_sdk::{
    FileViewerState, HostClient, PaneCursorShape, PaneInput, PaneLaunchRequest, PaneLaunchTarget,
    PaneModifiers, PanePixelRect, PanePointerButton, PanePointerKind, PaneThemePalette,
    PresentOptions, WorkspaceGitQueryRequest,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::markdown::{MarkdownBlock, parse_safe_markdown};
use crate::prompts::{PRESET_PROMPTS, build_guided_reading_prompt};
use crate::syntax::{GrammarPackRegistry, token_color};
use crate::viewer::{FileViewerModel, ViewerContent};

pub const CODE_READER_VIEW_KIND: &str = "code_reader";
const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
const TOP_BAR_H: i32 = 42;
const BANNER_H: i32 = 28;
const STATUS_H: i32 = 24;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderMode {
    #[default]
    Starter,
    Walkthrough,
    Diff,
    Questions,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StarterScopeKind {
    Files,
    #[default]
    Topic,
    GitDiff,
    PullRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReaderPaneState {
    #[serde(default)]
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub mode: ReaderMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub step_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(self, px: f32, py: f32) -> bool {
        let x = px as i32;
        let y = py as i32;
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[derive(Clone, Debug, Default)]
struct HitMap {
    tab_starter: Rect,
    tab_walkthrough: Rect,
    tab_diff: Rect,
    tab_questions: Rect,
    follow_toggle: Rect,
    banner_follow: Option<Rect>,
    history_back: Rect,
    history_fwd: Rect,
    focus_agent: Rect,
    scope_files: Rect,
    scope_topic: Rect,
    scope_diff: Rect,
    scope_pr: Rect,
    pr_rows: Vec<(Rect, u64)>,
    launch_agent: Rect,
    copy_prompt: Rect,
    submit_question: Rect,
    presets: Vec<(Rect, usize)>,
    steps: Vec<(Rect, String)>,
    jump_chips: Vec<(Rect, String, u32, Option<u32>)>,
}

pub enum ReaderAction {
    None,
    Redraw,
    CopyText(String),
    LaunchPairedAgent,
    CopyStarterPrompt,
    FocusAgent,
    LoadDiff,
    LoadPrList,
    LoadPrChecks(u64),
    LoadPrDiff(u64),
    SubmitQuestion,
    SyncContext,
    ToggleStepCompleted { step_id: String, completed: bool },
}

pub struct CodeReaderModel {
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    pub mode: ReaderMode,
    pub session: Option<ReadingSession>,
    pub active_step_id: Option<String>,
    pub following_agent: bool,
    pub pending_spotlight: Option<CodeSpotlight>,
    pub dim_surrounding: bool,
    pub starter_scope: StarterScopeKind,
    pub starter_files: String,
    pub starter_instruction: String,
    pub starter_provider: String,
    pub pr_list: Vec<PullRequestSummary>,
    pub selected_pr: Option<u64>,
    pub pr_checks: Vec<PrCheckItem>,
    pub pr_ci_rollup: CiRollupStatus,
    pub pr_error: Option<String>,
    pub can_post_pr_comment: bool,
    pub ime_preedit: String,
    pub question_composer_open: bool,
    pub question_draft: String,
    pub history: Vec<HistoryEntry>,
    pub history_idx: usize,
    pub viewer: FileViewerModel,
    pub diff_text: Option<String>,
    pub notice: Option<String>,
    pub guide_available: bool,
    pub theme: PaneThemePalette,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_factor: f32,
    hits: HitMap,
}

impl CodeReaderModel {
    pub fn new(
        host_id: Option<Uuid>,
        workspace_id: Uuid,
        theme: PaneThemePalette,
        width_px: u32,
        height_px: u32,
        scale_factor: f32,
    ) -> Self {
        Self {
            host_id,
            workspace_id,
            mode: ReaderMode::Starter,
            session: None,
            active_step_id: None,
            following_agent: true,
            pending_spotlight: None,
            dim_surrounding: true,
            starter_scope: StarterScopeKind::Topic,
            starter_files: String::new(),
            starter_instruction: String::new(),
            starter_provider: "claude".to_owned(),
            pr_list: Vec::new(),
            selected_pr: None,
            pr_checks: Vec::new(),
            pr_ci_rollup: CiRollupStatus::Unknown,
            pr_error: None,
            can_post_pr_comment: false,
            ime_preedit: String::new(),
            question_composer_open: false,
            question_draft: String::new(),
            history: Vec::new(),
            history_idx: 0,
            viewer: FileViewerModel::new(theme, width_px, height_px, scale_factor),
            diff_text: None,
            notice: None,
            guide_available: false,
            theme,
            width_px,
            height_px,
            scale_factor: scale_factor.max(1.0),
            hits: HitMap::default(),
        }
    }

    pub fn apply_session(&mut self, session: ReadingSession, host: Option<&HostClient>) {
        let should_follow = self.following_agent || self.session.is_none();
        self.session = Some(session.clone());
        if self.mode == ReaderMode::Starter && !session.steps.is_empty() {
            self.mode = ReaderMode::Walkthrough;
        }
        if let Some(spot) = session.spotlight {
            self.apply_spotlight(spot, host);
        } else if should_follow && let Some(first) = session.steps.first() {
            self.active_step_id = Some(first.id.clone());
            self.open_pointer(
                &first.primary_target.relative_path,
                first.primary_target.start_line,
                first.primary_target.end_line,
                Some(first.id.clone()),
                host,
            );
        }
    }

    pub fn apply_spotlight(&mut self, spotlight: CodeSpotlight, host: Option<&HostClient>) {
        if self.following_agent {
            self.pending_spotlight = None;
            self.active_step_id = spotlight.step_id.clone();
            self.dim_surrounding = spotlight.dim_surrounding;
            self.mode = ReaderMode::Walkthrough;
            self.open_pointer(
                &spotlight.target.relative_path,
                spotlight.target.start_line,
                spotlight.target.end_line,
                spotlight.step_id.clone(),
                host,
            );
        } else {
            self.pending_spotlight = Some(spotlight);
        }
    }

    pub fn apply_questions(&mut self, session_id: Uuid, questions: Vec<UserQuestionPin>) {
        if let Some(session) = &mut self.session
            && session.session_id == session_id
        {
            session.questions = questions;
        }
    }

    pub fn open_pointer(
        &mut self,
        path: &str,
        start_line: u32,
        end_line: u32,
        step_id: Option<String>,
        host: Option<&HostClient>,
    ) {
        let entry = HistoryEntry {
            path: path.to_owned(),
            start_line: start_line.max(1),
            end_line: end_line.max(start_line.max(1)),
            step_id,
        };
        if self.history_idx + 1 < self.history.len() {
            self.history.truncate(self.history_idx + 1);
        }
        if self.history.last() != Some(&entry) {
            self.history.push(entry.clone());
            if self.history.len() > 64 {
                self.history.remove(0);
            }
            self.history_idx = self.history.len().saturating_sub(1);
        }
        self.viewer.apply_state(FileViewerState {
            host_id: self.host_id,
            workspace_id: self.workspace_id,
            path: entry.path,
            start_line: Some(entry.start_line),
            end_line: Some(entry.end_line),
            source_uri: None,
        });
        if let Some(host) = host {
            self.viewer.load_file(host, false);
        }
    }

    pub fn history_back(&mut self, host: Option<&HostClient>) -> bool {
        if self.history.is_empty() || self.history_idx == 0 {
            return false;
        }
        self.history_idx -= 1;
        self.following_agent = false;
        self.load_history_entry(host);
        true
    }

    pub fn history_forward(&mut self, host: Option<&HostClient>) -> bool {
        if self.history_idx + 1 >= self.history.len() {
            return false;
        }
        self.history_idx += 1;
        self.following_agent = false;
        self.load_history_entry(host);
        true
    }

    fn load_history_entry(&mut self, host: Option<&HostClient>) {
        let Some(entry) = self.history.get(self.history_idx).cloned() else {
            return;
        };
        self.active_step_id = entry.step_id;
        self.viewer.apply_state(FileViewerState {
            host_id: self.host_id,
            workspace_id: self.workspace_id,
            path: entry.path,
            start_line: Some(entry.start_line),
            end_line: Some(entry.end_line),
            source_uri: None,
        });
        if let Some(host) = host {
            self.viewer.load_file(host, false);
        }
    }

    pub fn build_reading_request_payload(&self) -> SetReadingRequestPayload {
        let scope = match self.starter_scope {
            StarterScopeKind::Files => ReadingScope::Files {
                paths: self
                    .starter_files
                    .split([',', '\n'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
            },
            StarterScopeKind::Topic => ReadingScope::Topic {
                query: if self.starter_instruction.trim().is_empty() {
                    "architecture overview".to_owned()
                } else {
                    self.starter_instruction.trim().to_owned()
                },
            },
            StarterScopeKind::GitDiff => ReadingScope::GitDiff {
                base_ref: None,
                head_ref: None,
            },
            StarterScopeKind::PullRequest => {
                let selected = self
                    .selected_pr
                    .and_then(|num| self.pr_list.iter().find(|pr| pr.number == num))
                    .or_else(|| self.pr_list.first());
                match selected {
                    Some(pr) => ReadingScope::PullRequest {
                        number: pr.number,
                        title: Some(pr.title.clone()),
                    },
                    None => ReadingScope::PullRequest {
                        number: self.selected_pr.unwrap_or(0),
                        title: None,
                    },
                }
            }
        };
        let instruction = if self.starter_instruction.trim().is_empty() {
            PRESET_PROMPTS[0].1.to_owned()
        } else {
            self.starter_instruction.trim().to_owned()
        };
        SetReadingRequestPayload {
            workspace_id: self.workspace_id,
            scope,
            instruction,
            provider_id: Some(self.starter_provider.clone()),
            agent_pane_id: None,
        }
    }

    pub fn current_context(&self) -> UserReadingContext {
        UserReadingContext {
            workspace_id: self.workspace_id,
            session_id: self.session.as_ref().map(|s| s.session_id),
            active_step_id: self.active_step_id.clone(),
            active_path: self.viewer.state.as_ref().map(|s| s.path.clone()),
            selection_start_line: self.viewer.anchor_start,
            selection_end_line: self.viewer.anchor_end,
            following_agent: self.following_agent,
            updated_unix_ms: 0,
        }
    }

    pub fn status_summary(&self) -> String {
        match self.mode {
            ReaderMode::Starter => match self.selected_pr {
                Some(num) if self.starter_scope == StarterScopeKind::PullRequest => {
                    format!("Code Reader · Starter (PR #{num})")
                }
                _ => "Code Reader · Starter".to_owned(),
            },
            ReaderMode::Diff => match self.selected_pr {
                Some(num) if self.starter_scope == StarterScopeKind::PullRequest => {
                    format!(
                        "Code Reader · Diff PR #{num} [{}]",
                        ci_badge_label(self.pr_ci_rollup)
                    )
                }
                _ => "Code Reader · Diff".to_owned(),
            },
            ReaderMode::Questions => {
                let open = self
                    .session
                    .as_ref()
                    .map(|s| s.questions.iter().filter(|q| !q.resolved).count())
                    .unwrap_or(0);
                format!("Code Reader · {open} open questions")
            }
            ReaderMode::Walkthrough => {
                let follow = if self.following_agent {
                    "follow"
                } else {
                    "detour"
                };
                if let Some(session) = &self.session {
                    let done = session.steps.iter().filter(|s| s.completed).count();
                    format!(
                        "{} ({done}/{}, {follow})",
                        session.title,
                        session.steps.len()
                    )
                } else {
                    format!("Code Reader · {follow}")
                }
            }
        }
    }

    pub fn launch_paired_agent(&mut self, host: &HostClient) -> Result<Option<String>, String> {
        let req_payload = self.build_reading_request_payload();
        let req_resp = call_guide_json::<_, corvid_code_guide::ReadingRequest>(
            host,
            self.host_id,
            "set_reading_request",
            &req_payload,
        )
        .map_err(|e| format!("code.guide.v1 unavailable: {e}"))?;
        let prompt = build_guided_reading_prompt(&req_resp);

        #[derive(Deserialize)]
        struct GuidedSpec {
            display_name: String,
            argv: Vec<String>,
            prompt_passed_via_argv: bool,
        }
        let spec: GuidedSpec = host
            .call_service_json(
                AI_AGENTS_SERVICE_ID,
                "resolve_guided_launch_spec",
                &serde_json::json!({
                    "provider_id": self.starter_provider,
                    "prompt": prompt,
                }),
            )
            .map_err(|e| format!("ai.agents.v1 unavailable: {e}"))?;

        host.launch_pane(PaneLaunchRequest {
            label: spec.display_name,
            argv: spec.argv,
            target: PaneLaunchTarget::SplitHorizontal,
            host_id: self.host_id,
            workspace_id: Some(self.workspace_id),
        })
        .map_err(|e| format!("failed to launch agent pane: {e}"))?;

        if spec.prompt_passed_via_argv {
            self.notice = Some("Launched paired agent".to_owned());
            Ok(None)
        } else {
            self.notice = Some("Launched agent — prompt copied to clipboard".to_owned());
            Ok(Some(prompt))
        }
    }

    pub fn load_git_diff(&mut self, host: &HostClient) {
        let resp = host.workspace_git_query(WorkspaceGitQueryRequest {
            workspace_id: self.workspace_id,
            op: "diff".to_owned(),
            args: Vec::new(),
            max_bytes: Some(128 * 1024),
            host_id: self.host_id,
        });
        match resp {
            Ok(diff) => {
                let text = String::from_utf8_lossy(&diff.stdout).into_owned();
                self.diff_text = Some(text.clone());
                self.viewer.apply_state(FileViewerState {
                    host_id: self.host_id,
                    workspace_id: self.workspace_id,
                    path: "workspace.diff".to_owned(),
                    start_line: Some(1),
                    end_line: Some(1),
                    source_uri: None,
                });
                self.viewer.content = ViewerContent::Text {
                    lines: text.lines().map(str::to_owned).collect(),
                    loaded_bytes: diff.stdout.len() as u64,
                    total_bytes: diff.stdout.len() as u64,
                    truncated: diff.truncated,
                };
                self.viewer.invalidate_highlights();
            }
            Err(err) => {
                self.notice = Some(format!("Diff unavailable: {err}"));
            }
        }
    }

    pub fn load_pr_list(&mut self, host: &HostClient) {
        self.pr_error = None;
        self.can_post_pr_comment = call_scm_json::<_, ScmCapabilitiesResponse>(
            host,
            self.host_id,
            "get_capabilities",
            &serde_json::json!({}),
        )
        .map(|caps| caps.can_post_pr_comment)
        .unwrap_or(false);
        let query = PrListQuery {
            workspace_id: self.workspace_id,
            state: Some("open".to_owned()),
            limit: None,
        };
        match call_scm_json::<_, PrListResponse>(host, self.host_id, "list_prs", &query) {
            Ok(resp) => {
                self.pr_list = resp.pull_requests;
                if self.selected_pr.is_none()
                    && let Some(first) = self.pr_list.first()
                {
                    self.selected_pr = Some(first.number);
                    self.pr_ci_rollup = first.ci_status;
                }
                if let Some(num) = self.selected_pr {
                    self.load_pr_checks(host, num);
                }
            }
            Err(err) => {
                self.pr_error = Some(err.clone());
                self.notice = Some(format!("PR list unavailable: {err}"));
            }
        }
    }

    pub fn load_pr_checks(&mut self, host: &HostClient, number: u64) {
        let query = PrNumberQuery {
            workspace_id: self.workspace_id,
            number,
        };
        match call_scm_json::<_, PrChecksResponse>(host, self.host_id, "get_pr_checks", &query) {
            Ok(resp) => {
                self.pr_ci_rollup = resp.rollup;
                self.pr_checks = resp.checks;
                if let Some(pr) = self.pr_list.iter_mut().find(|p| p.number == number) {
                    pr.ci_status = resp.rollup;
                }
            }
            Err(err) => {
                self.notice = Some(format!("PR checks unavailable: {err}"));
            }
        }
    }

    pub fn load_pr_diff(&mut self, host: &HostClient, number: u64) {
        let query = PrNumberQuery {
            workspace_id: self.workspace_id,
            number,
        };
        match call_scm_json::<_, PrDiffResponse>(host, self.host_id, "get_pr_diff", &query) {
            Ok(resp) => {
                let len = resp.diff.len() as u64;
                self.diff_text = Some(resp.diff.clone());
                self.viewer.apply_state(FileViewerState {
                    host_id: self.host_id,
                    workspace_id: self.workspace_id,
                    path: format!("PR #{number}.diff"),
                    start_line: Some(1),
                    end_line: Some(1),
                    source_uri: None,
                });
                self.viewer.content = ViewerContent::Text {
                    lines: resp.diff.lines().map(str::to_owned).collect(),
                    loaded_bytes: len,
                    total_bytes: len,
                    truncated: resp.truncated,
                };
                self.viewer.invalidate_highlights();
            }
            Err(err) => {
                self.notice = Some(format!("PR diff unavailable: {err}"));
            }
        }
    }

    pub fn submit_question(&mut self, host: &HostClient) {
        let Some(session_id) = self.session.as_ref().map(|s| s.session_id) else {
            self.notice = Some("No active walkthrough session".to_owned());
            return;
        };
        let draft = self.question_draft.trim().to_owned();
        if draft.is_empty() {
            return;
        }
        let path = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.clone())
            .unwrap_or_else(|| "README.md".to_owned());
        let start = self.viewer.anchor_start.unwrap_or(1);
        let end = self.viewer.anchor_end.unwrap_or(start);
        let payload = AddUserQuestionPayload {
            session_id,
            relative_path: path,
            start_line: start,
            end_line: end,
            question: draft,
        };
        match call_guide_json::<_, UserQuestionPin>(
            host,
            self.host_id,
            "add_user_question",
            &payload,
        ) {
            Ok(pin) => {
                if let Some(session) = &mut self.session {
                    session.questions.push(pin);
                }
                self.question_draft.clear();
                self.question_composer_open = false;
                self.notice = Some("Question pinned".to_owned());
            }
            Err(err) => {
                self.notice = Some(format!("Question pin failed: {err}"));
            }
        }
    }

    pub fn sync_context(&self, host: &HostClient) {
        let _ = call_guide_json::<_, UserReadingContext>(
            host,
            self.host_id,
            "update_reader_context",
            &self.current_context(),
        );
    }

    pub fn toggle_step_completed(&mut self, host: &HostClient, step_id: &str, completed: bool) {
        let Some(session_id) = self.session.as_ref().map(|s| s.session_id) else {
            return;
        };
        if let Ok(updated) = call_guide_json::<_, ReadingSession>(
            host,
            self.host_id,
            "set_step_completed",
            &SetStepCompletedPayload {
                session_id,
                step_id: step_id.to_owned(),
                completed,
            },
        ) {
            self.session = Some(updated);
        }
    }

    pub fn handle_input(&mut self, input: PaneInput, host: Option<&HostClient>) -> ReaderAction {
        match input {
            PaneInput::Theme(theme) => {
                self.theme = theme;
                self.viewer.theme = theme;
                ReaderAction::Redraw
            }
            PaneInput::Resize {
                width_px,
                height_px,
                scale_factor,
            } => {
                self.width_px = width_px;
                self.height_px = height_px;
                self.scale_factor = scale_factor.max(1.0);
                ReaderAction::Redraw
            }
            PaneInput::ImePreedit { text, .. } => {
                self.ime_preedit = text;
                ReaderAction::Redraw
            }
            PaneInput::ImeCommit { text } => {
                self.ime_preedit.clear();
                if self.mode == ReaderMode::Starter {
                    self.starter_instruction.push_str(&text);
                    return ReaderAction::Redraw;
                }
                if self.question_composer_open {
                    self.question_draft.push_str(&text);
                    return ReaderAction::Redraw;
                }
                ReaderAction::None
            }
            PaneInput::ImeCancel => {
                self.ime_preedit.clear();
                ReaderAction::Redraw
            }
            PaneInput::Pointer {
                kind: PanePointerKind::Down,
                button: PanePointerButton::Left,
                x,
                y,
                ..
            } => self.handle_click(x, y, host),
            PaneInput::Key {
                pressed: true,
                key,
                text,
                modifiers,
                ..
            } => self.handle_key(&key, text.as_deref(), modifiers, host),
            other => {
                let _ = self.viewer.handle_input(other);
                ReaderAction::Redraw
            }
        }
    }

    fn handle_click(&mut self, x: f32, y: f32, host: Option<&HostClient>) -> ReaderAction {
        if self.hits.tab_starter.contains(x, y) {
            self.mode = ReaderMode::Starter;
            return ReaderAction::Redraw;
        }
        if self.hits.tab_walkthrough.contains(x, y) {
            self.mode = ReaderMode::Walkthrough;
            return ReaderAction::Redraw;
        }
        if self.hits.tab_diff.contains(x, y) {
            self.mode = ReaderMode::Diff;
            if self.starter_scope == StarterScopeKind::PullRequest
                && let Some(num) = self.selected_pr
            {
                return ReaderAction::LoadPrDiff(num);
            }
            return ReaderAction::LoadDiff;
        }
        if self.hits.tab_questions.contains(x, y) {
            self.mode = ReaderMode::Questions;
            return ReaderAction::Redraw;
        }
        if self.hits.follow_toggle.contains(x, y) {
            self.following_agent = !self.following_agent;
            if self.following_agent
                && let Some(spot) = self.pending_spotlight.take()
            {
                self.apply_spotlight(spot, host);
            }
            return ReaderAction::SyncContext;
        }
        if let Some(banner_btn) = self.hits.banner_follow
            && banner_btn.contains(x, y)
            && let Some(spot) = self.pending_spotlight.take()
        {
            self.following_agent = true;
            self.apply_spotlight(spot, host);
            return ReaderAction::SyncContext;
        }
        if self.hits.history_back.contains(x, y) {
            self.history_back(host);
            return ReaderAction::SyncContext;
        }
        if self.hits.history_fwd.contains(x, y) {
            self.history_forward(host);
            return ReaderAction::SyncContext;
        }
        if self.hits.focus_agent.contains(x, y) {
            return ReaderAction::FocusAgent;
        }

        if self.mode == ReaderMode::Starter {
            if self.hits.scope_files.contains(x, y) {
                self.starter_scope = StarterScopeKind::Files;
                return ReaderAction::Redraw;
            }
            if self.hits.scope_topic.contains(x, y) {
                self.starter_scope = StarterScopeKind::Topic;
                return ReaderAction::Redraw;
            }
            if self.hits.scope_diff.contains(x, y) {
                self.starter_scope = StarterScopeKind::GitDiff;
                return ReaderAction::Redraw;
            }
            if self.hits.scope_pr.contains(x, y) {
                self.starter_scope = StarterScopeKind::PullRequest;
                return ReaderAction::LoadPrList;
            }
            for (rect, num) in self.hits.pr_rows.clone() {
                if rect.contains(x, y) {
                    self.selected_pr = Some(num);
                    if let Some(pr) = self.pr_list.iter().find(|p| p.number == num) {
                        self.pr_ci_rollup = pr.ci_status;
                    }
                    return ReaderAction::LoadPrChecks(num);
                }
            }
            if self.hits.launch_agent.contains(x, y) {
                return ReaderAction::LaunchPairedAgent;
            }
            if self.hits.copy_prompt.contains(x, y) {
                return ReaderAction::CopyStarterPrompt;
            }
            for (rect, idx) in &self.hits.presets {
                if rect.contains(x, y) {
                    self.starter_instruction = PRESET_PROMPTS[*idx].1.to_owned();
                    return ReaderAction::Redraw;
                }
            }
        }

        if self.mode == ReaderMode::Walkthrough {
            for (rect, step_id) in self.hits.steps.clone() {
                if rect.contains(x, y) {
                    let step = self
                        .session
                        .as_ref()
                        .and_then(|s| s.steps.iter().find(|st| st.id == step_id))
                        .cloned();
                    if let Some(step) = step {
                        self.active_step_id = Some(step.id.clone());
                        self.following_agent = false;
                        self.open_pointer(
                            &step.primary_target.relative_path,
                            step.primary_target.start_line,
                            step.primary_target.end_line,
                            Some(step.id.clone()),
                            host,
                        );
                        return ReaderAction::SyncContext;
                    }
                }
            }
            for (rect, path, start, end) in self.hits.jump_chips.clone() {
                if rect.contains(x, y) {
                    self.following_agent = false;
                    self.open_pointer(
                        &path,
                        start,
                        end.unwrap_or(start),
                        self.active_step_id.clone(),
                        host,
                    );
                    return ReaderAction::SyncContext;
                }
            }
        }

        if self.question_composer_open && self.hits.submit_question.contains(x, y) {
            return ReaderAction::SubmitQuestion;
        }
        ReaderAction::None
    }

    fn handle_key(
        &mut self,
        key: &str,
        text: Option<&str>,
        modifiers: PaneModifiers,
        host: Option<&HostClient>,
    ) -> ReaderAction {
        if modifiers.alt && key == "left" {
            self.history_back(host);
            return ReaderAction::SyncContext;
        }
        if modifiers.alt && key == "right" {
            self.history_forward(host);
            return ReaderAction::SyncContext;
        }

        if self.mode == ReaderMode::Starter {
            match key {
                "backspace" => {
                    self.starter_instruction.pop();
                    return ReaderAction::Redraw;
                }
                "enter" if !modifiers.shift => {
                    return ReaderAction::LaunchPairedAgent;
                }
                "enter" => {
                    self.starter_instruction.push('\n');
                    return ReaderAction::Redraw;
                }
                _ => {
                    if let Some(t) = text
                        && !modifiers.ctrl
                        && !modifiers.meta
                    {
                        self.starter_instruction.push_str(t);
                        return ReaderAction::Redraw;
                    }
                    return ReaderAction::None;
                }
            }
        }

        if self.question_composer_open {
            match key {
                "escape" => {
                    self.question_composer_open = false;
                    return ReaderAction::Redraw;
                }
                "backspace" => {
                    self.question_draft.pop();
                    return ReaderAction::Redraw;
                }
                "enter" => {
                    return ReaderAction::SubmitQuestion;
                }
                _ => {
                    if let Some(t) = text
                        && !modifiers.ctrl
                        && !modifiers.meta
                    {
                        self.question_draft.push_str(t);
                        return ReaderAction::Redraw;
                    }
                    return ReaderAction::None;
                }
            }
        }

        match key {
            "d" => {
                self.dim_surrounding = !self.dim_surrounding;
                ReaderAction::Redraw
            }
            "f" => {
                self.following_agent = !self.following_agent;
                if self.following_agent
                    && let Some(spot) = self.pending_spotlight.take()
                {
                    self.apply_spotlight(spot, host);
                }
                ReaderAction::SyncContext
            }
            "q" => {
                self.question_composer_open = true;
                ReaderAction::Redraw
            }
            "x" => {
                if let Some(step_id) = self.active_step_id.clone()
                    && let Some(step) = self
                        .session
                        .as_ref()
                        .and_then(|s| s.steps.iter().find(|st| st.id == step_id))
                {
                    return ReaderAction::ToggleStepCompleted {
                        step_id,
                        completed: !step.completed,
                    };
                }
                ReaderAction::None
            }
            _ => {
                let _ = self.viewer.handle_input(PaneInput::Key {
                    pressed: true,
                    repeat: false,
                    key: key.to_owned(),
                    text: text.map(str::to_owned),
                    modifiers,
                });
                ReaderAction::Redraw
            }
        }
    }

    pub fn ime_cursor_rect(&self) -> Option<PanePixelRect> {
        if self.mode == ReaderMode::Starter {
            return Some(PanePixelRect {
                x: 28,
                y: (TOP_BAR_H + 120) as u32,
                width: 2,
                height: 20,
            });
        }
        if self.question_composer_open {
            return Some(PanePixelRect {
                x: 28,
                y: self.height_px.saturating_sub(STATUS_H as u32 + 44),
                width: 2,
                height: 18,
            });
        }
        None
    }

    pub fn render(
        &mut self,
        buf: &mut [u8],
        stride_bytes: u32,
        text_renderer: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
    ) -> PresentOptions {
        let w = self.width_px as i32;
        let h = self.height_px as i32;
        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let mut canvas = OffscreenCanvas::new(buf, self.width_px, self.height_px, stride_bytes);
        canvas.clear(bg);
        self.hits = HitMap::default();

        // Top bar
        canvas.fill_rect(0, 0, w, TOP_BAR_H, surface, 255);
        canvas.draw_hline(0, TOP_BAR_H - 1, w, border, 255);

        let mut rx = w - 10;
        let mut right_limit = w - 10;
        let show_right = w >= 420;
        if show_right {
            let focus_r = Rect {
                x: rx - 88,
                y: 8,
                w: 88,
                h: 26,
            };
            canvas.fill_rounded_rect(focus_r.x, focus_r.y, focus_r.w, focus_r.h, 4, surface, 255);
            canvas.stroke_rect(focus_r.x, focus_r.y, focus_r.w, focus_r.h, border, 255);
            text_renderer.draw_text(
                &mut canvas,
                focus_r.x + 8,
                focus_r.y + 5,
                "Focus Agent",
                11.0,
                16.0,
                fg,
                false,
            );
            self.hits.focus_agent = focus_r;
            rx = focus_r.x - 6;

            let follow_label = if self.following_agent {
                "Follow"
            } else {
                "Detour"
            };
            let follow_r = Rect {
                x: rx - 62,
                y: 8,
                w: 62,
                h: 26,
            };
            let f_fill = if self.following_agent {
                mix_rgb(surface, accent, 55)
            } else {
                surface
            };
            canvas.fill_rounded_rect(
                follow_r.x, follow_r.y, follow_r.w, follow_r.h, 4, f_fill, 255,
            );
            canvas.stroke_rect(
                follow_r.x,
                follow_r.y,
                follow_r.w,
                follow_r.h,
                if self.following_agent { accent } else { border },
                255,
            );
            text_renderer.draw_text(
                &mut canvas,
                follow_r.x + 12,
                follow_r.y + 5,
                follow_label,
                11.0,
                16.0,
                if self.following_agent { accent } else { fg },
                false,
            );
            self.hits.follow_toggle = follow_r;
            rx = follow_r.x - 6;

            if w >= 520 {
                let fwd_r = Rect {
                    x: rx - 26,
                    y: 8,
                    w: 26,
                    h: 26,
                };
                let back_r = Rect {
                    x: fwd_r.x - 30,
                    y: 8,
                    w: 26,
                    h: 26,
                };
                canvas.stroke_rect(back_r.x, back_r.y, back_r.w, back_r.h, border, 255);
                canvas.stroke_rect(fwd_r.x, fwd_r.y, fwd_r.w, fwd_r.h, border, 255);
                text_renderer.draw_text(
                    &mut canvas,
                    back_r.x + 8,
                    back_r.y + 5,
                    "<",
                    12.0,
                    16.0,
                    fg,
                    true,
                );
                text_renderer.draw_text(
                    &mut canvas,
                    fwd_r.x + 8,
                    fwd_r.y + 5,
                    ">",
                    12.0,
                    16.0,
                    fg,
                    true,
                );
                self.hits.history_back = back_r;
                self.hits.history_fwd = fwd_r;
                right_limit = back_r.x - 8;
            } else {
                right_limit = follow_r.x - 8;
            }
        }

        let mut tx = 10;
        for (label, target_mode, slot) in [
            ("Starter", ReaderMode::Starter, 0),
            ("Walkthrough", ReaderMode::Walkthrough, 1),
            ("Diff", ReaderMode::Diff, 2),
            ("Questions", ReaderMode::Questions, 3),
        ] {
            let tw = text_renderer.measure_text(label, 12.0, false) + 18;
            if tx + tw > right_limit {
                break;
            }
            let rect = Rect {
                x: tx,
                y: 8,
                w: tw,
                h: 26,
            };
            let active = self.mode == target_mode;
            let fill = if active {
                mix_rgb(surface, accent, 70)
            } else {
                surface
            };
            let stroke = if active { accent } else { border };
            canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 4, fill, 255);
            canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, stroke, 255);
            text_renderer.draw_text(
                &mut canvas,
                rect.x + 9,
                rect.y + 5,
                label,
                12.0,
                16.0,
                if active { accent } else { fg },
                false,
            );
            match slot {
                0 => self.hits.tab_starter = rect,
                1 => self.hits.tab_walkthrough = rect,
                2 => self.hits.tab_diff = rect,
                _ => self.hits.tab_questions = rect,
            }
            tx += tw + 6;
        }

        let mut content_y = TOP_BAR_H;
        if let Some(spot) = &self.pending_spotlight {
            canvas.fill_rect(0, content_y, w, BANNER_H, mix_rgb(surface, accent, 42), 255);
            let msg = format!(
                "Agent -> {}:{}",
                spot.target.relative_path, spot.target.start_line
            );
            text_renderer.draw_text(&mut canvas, 12, content_y + 5, &msg, 12.0, 18.0, fg, true);
            let btn = Rect {
                x: w - 76,
                y: content_y + 3,
                w: 66,
                h: 22,
            };
            canvas.fill_rounded_rect(btn.x, btn.y, btn.w, btn.h, 4, accent, 255);
            text_renderer.draw_text(
                &mut canvas,
                btn.x + 12,
                btn.y + 3,
                "Follow",
                11.0,
                16.0,
                bg,
                false,
            );
            self.hits.banner_follow = Some(btn);
            content_y += BANNER_H;
        }

        let body_h = (h - content_y - STATUS_H).max(0);
        match self.mode {
            ReaderMode::Starter => {
                self.render_starter(&mut canvas, text_renderer, content_y, w);
            }
            ReaderMode::Walkthrough => {
                self.render_walkthrough(&mut canvas, text_renderer, grammars, content_y, body_h, w);
            }
            ReaderMode::Diff => {
                self.render_diff(&mut canvas, text_renderer, grammars, content_y, body_h, w);
            }
            ReaderMode::Questions => {
                self.render_questions(&mut canvas, text_renderer, content_y, w);
            }
        }

        // Status bar
        let sy = h - STATUS_H;
        canvas.fill_rect(0, sy, w, STATUS_H, surface, 255);
        canvas.draw_hline(0, sy, w, border, 255);
        let status_text = if let Some(notice) = &self.notice {
            format!("{notice} · {}", self.status_summary())
        } else {
            format!(
                "{} · d dim · f follow · q ask · x done",
                self.status_summary()
            )
        };
        canvas.with_clip(10, sy, (w - 20).max(0), STATUS_H, |c| {
            text_renderer.draw_text(c, 10, sy + 3, &status_text, 11.0, 18.0, muted, false);
        });

        PresentOptions {
            dirty_rects: Vec::new(),
            cursor_shape: PaneCursorShape::Default,
            ime_cursor_rect: self.ime_cursor_rect(),
            status_summary: Some(self.status_summary()),
        }
    }

    fn render_starter(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        top: i32,
        w: i32,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        text.draw_text(
            canvas,
            20,
            top + 16,
            "Guided Code Reading",
            16.0,
            22.0,
            fg,
            false,
        );
        canvas.with_clip(20, top + 42, (w - 40).max(0), 20, |c| {
            text.draw_text(
                c,
                20,
                top + 42,
                "Choose scope, write an instruction, and launch your official CLI agent alongside this pane.",
                12.0,
                18.0,
                muted,
                false,
            );
        });

        let mut sx = 20;
        for (label, kind, slot) in [
            ("Files", StarterScopeKind::Files, 0),
            ("Topic", StarterScopeKind::Topic, 1),
            ("Git Diff", StarterScopeKind::GitDiff, 2),
            ("PR", StarterScopeKind::PullRequest, 3),
        ] {
            let r = Rect {
                x: sx,
                y: top + 72,
                w: 82,
                h: 28,
            };
            let active = self.starter_scope == kind;
            canvas.fill_rounded_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                4,
                if active {
                    mix_rgb(surface, accent, 65)
                } else {
                    surface
                },
                255,
            );
            canvas.stroke_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                if active { accent } else { border },
                255,
            );
            text.draw_text(
                canvas,
                r.x + 14,
                r.y + 6,
                label,
                12.0,
                16.0,
                if active { accent } else { fg },
                false,
            );
            match slot {
                0 => self.hits.scope_files = r,
                1 => self.hits.scope_topic = r,
                2 => self.hits.scope_diff = r,
                _ => self.hits.scope_pr = r,
            }
            sx += 90;
        }

        let box_w = (w - 40).max(160);
        let mut cursor_y = top + 114;
        if self.starter_scope == StarterScopeKind::PullRequest {
            let panel_h = 112;
            canvas.fill_rounded_rect(20, cursor_y, box_w, panel_h, 6, surface, 255);
            canvas.stroke_rect(20, cursor_y, box_w, panel_h, border, 255);
            let mut ry = cursor_y + 8;
            let text_w = (box_w - 20).max(0);
            if let Some(err) = &self.pr_error {
                canvas.with_clip(30, ry, text_w, panel_h - 32, |c| {
                    text.draw_text(c, 30, ry, err, 11.0, 16.0, muted, false);
                });
            } else if self.pr_list.is_empty() {
                canvas.with_clip(30, ry, text_w, 18, |c| {
                    text.draw_text(
                        c,
                        30,
                        ry,
                        "No open pull requests loaded from scm.pr.v1.",
                        11.0,
                        16.0,
                        muted,
                        false,
                    );
                });
            } else {
                for pr in self.pr_list.iter().take(3) {
                    let row = Rect {
                        x: 26,
                        y: ry,
                        w: (box_w - 12).max(40),
                        h: 24,
                    };
                    let selected = self.selected_pr == Some(pr.number);
                    if selected {
                        canvas.fill_rounded_rect(
                            row.x,
                            row.y,
                            row.w,
                            row.h,
                            4,
                            mix_rgb(surface, accent, 55),
                            255,
                        );
                    }
                    let badge = format!("[{}]", ci_badge_label(pr.ci_status));
                    let badge_col = ci_badge_color(pr.ci_status, accent, fg, muted);
                    let draft = if pr.is_draft { " (draft)" } else { "" };
                    let label = format!("#{}{} {}", pr.number, draft, pr.title);
                    canvas.with_clip(row.x + 6, row.y + 3, row.w - 12, 18, |c| {
                        let bw = text.draw_text(
                            c,
                            row.x + 6,
                            row.y + 3,
                            &badge,
                            11.0,
                            16.0,
                            badge_col,
                            true,
                        );
                        text.draw_text(
                            c,
                            row.x + 12 + bw,
                            row.y + 3,
                            &label,
                            11.0,
                            16.0,
                            if selected { accent } else { fg },
                            false,
                        );
                    });
                    self.hits.pr_rows.push((row, pr.number));
                    ry += 26;
                }
            }
            if !self.can_post_pr_comment {
                canvas.with_clip(30, cursor_y + panel_h - 20, text_w, 16, |c| {
                    text.draw_text(
                        c,
                        30,
                        cursor_y + panel_h - 20,
                        "Read-only PR mode (opt-in write.pr_comment not granted)",
                        10.0,
                        14.0,
                        muted,
                        false,
                    );
                });
            }
            cursor_y += panel_h + 10;
        }

        let input_h = if self.starter_scope == StarterScopeKind::PullRequest {
            58
        } else {
            86
        };
        canvas.fill_rounded_rect(20, cursor_y, box_w, input_h, 6, surface, 255);
        canvas.stroke_rect(20, cursor_y, box_w, input_h, border, 255);
        let displayed = if self.starter_instruction.is_empty() && self.ime_preedit.is_empty() {
            "e.g. Explain how OSC 7577 resume tokens work end-to-end...".to_owned()
        } else {
            format!("{}{}", self.starter_instruction, self.ime_preedit)
        };
        let color = if self.starter_instruction.is_empty() && self.ime_preedit.is_empty() {
            muted
        } else {
            fg
        };
        canvas.with_clip(
            30,
            cursor_y + 10,
            (box_w - 20).max(0),
            (input_h - 16).max(0),
            |c| {
                text.draw_text(c, 30, cursor_y + 10, &displayed, 13.0, 18.0, color, false);
            },
        );

        let mut px = 20;
        let py = cursor_y + input_h + 12;
        for (idx, (label, _)) in PRESET_PROMPTS.iter().enumerate() {
            let pw = text.measure_text(label, 11.0, false) + 18;
            if px + pw > w - 20 {
                break;
            }
            let r = Rect {
                x: px,
                y: py,
                w: pw,
                h: 24,
            };
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 4, surface, 255);
            canvas.stroke_rect(r.x, r.y, r.w, r.h, border, 255);
            text.draw_text(canvas, r.x + 9, r.y + 4, label, 11.0, 16.0, muted, false);
            self.hits.presets.push((r, idx));
            px += pw + 8;
        }

        let btn_y = py + 38;
        let launch_r = Rect {
            x: 20,
            y: btn_y,
            w: 170,
            h: 32,
        };
        canvas.fill_rounded_rect(
            launch_r.x, launch_r.y, launch_r.w, launch_r.h, 6, accent, 255,
        );
        text.draw_text(
            canvas,
            launch_r.x + 18,
            launch_r.y + 7,
            "Launch Paired Agent",
            12.0,
            18.0,
            self.theme.background_rgb,
            false,
        );
        self.hits.launch_agent = launch_r;

        let copy_r = Rect {
            x: 200,
            y: btn_y,
            w: 112,
            h: 32,
        };
        canvas.fill_rounded_rect(copy_r.x, copy_r.y, copy_r.w, copy_r.h, 6, surface, 255);
        canvas.stroke_rect(copy_r.x, copy_r.y, copy_r.w, copy_r.h, border, 255);
        text.draw_text(
            canvas,
            copy_r.x + 18,
            copy_r.y + 7,
            "Copy Prompt",
            12.0,
            18.0,
            fg,
            false,
        );
        self.hits.copy_prompt = copy_r;
    }

    fn render_walkthrough(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        top: i32,
        body_h: i32,
        w: i32,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let left_w = (w / 3).clamp(180, 320);
        canvas.fill_rect(0, top, left_w, body_h, surface, 255);
        canvas.draw_vline(left_w - 1, top, body_h, border, 255);

        let mut y = top + 10;
        let active_step: Option<WalkthroughStep> = if let Some(session) = &self.session {
            text.draw_text(canvas, 12, y, &session.title, 13.0, 18.0, fg, false);
            y += 26;
            for step in &session.steps {
                let is_active = self.active_step_id.as_deref() == Some(step.id.as_str());
                let r = Rect {
                    x: 8,
                    y,
                    w: left_w - 16,
                    h: 26,
                };
                if is_active {
                    canvas.fill_rounded_rect(
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        4,
                        mix_rgb(surface, accent, 55),
                        255,
                    );
                }
                let mark = if step.completed { "[x]" } else { "[ ]" };
                let label = format!("{mark} {}. {}", step.order, step.title);
                text.draw_text(
                    canvas,
                    r.x + 6,
                    r.y + 4,
                    &label,
                    12.0,
                    18.0,
                    if is_active { accent } else { fg },
                    false,
                );
                self.hits.steps.push((r, step.id.clone()));
                y += 30;
            }
            session
                .steps
                .iter()
                .find(|s| self.active_step_id.as_deref() == Some(s.id.as_str()))
                .cloned()
        } else {
            text.draw_text(
                canvas,
                12,
                y,
                "Waiting for walkthrough...",
                12.0,
                18.0,
                muted,
                false,
            );
            None
        };

        if let Some(step) = active_step {
            y += 10;
            canvas.draw_hline(10, y, left_w - 20, border, 255);
            y += 10;
            let parsed = parse_safe_markdown(&step.markdown);
            for block in parsed.blocks.iter().take(10) {
                let (txt, col) = match block {
                    MarkdownBlock::Heading(s) => (s.as_str(), accent),
                    MarkdownBlock::Paragraph(s) => (s.as_str(), fg),
                    MarkdownBlock::Bullet(s) => (s.as_str(), fg),
                    MarkdownBlock::CodeBlock(lines) => {
                        (lines.first().map(String::as_str).unwrap_or(""), muted)
                    }
                };
                if y + 18 > top + body_h {
                    break;
                }
                canvas.with_clip(12, y, left_w - 24, 18, |c| {
                    text.draw_text(c, 12, y, txt, 11.0, 16.0, col, false);
                });
                y += 18;
            }
            for chip in parsed.jump_chips.iter().take(6) {
                if y + 22 > top + body_h {
                    break;
                }
                let r = Rect {
                    x: 12,
                    y,
                    w: left_w - 24,
                    h: 20,
                };
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 3, mix_rgb(surface, accent, 38), 255);
                text.draw_text(
                    canvas,
                    r.x + 6,
                    r.y + 2,
                    &chip.label,
                    11.0,
                    16.0,
                    accent,
                    true,
                );
                self.hits
                    .jump_chips
                    .push((r, chip.path.clone(), chip.start_line, chip.end_line));
                y += 24;
            }
        }

        // Right code viewport
        self.viewer.ensure_highlights(grammars);
        let code_x = left_w + 10;
        let code_w = (w - code_x - 10).max(0);
        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("No file");
        text.draw_text(
            canvas,
            code_x,
            top + 8,
            path_label,
            12.0,
            18.0,
            accent,
            true,
        );
        let mut cy = top + 30;
        if let ViewerContent::Text { lines, .. } = &self.viewer.content {
            let visible = ((body_h - 36).max(20) / 20) as usize;
            let anchor_s = self.viewer.anchor_start;
            let anchor_e = self.viewer.anchor_end.or(anchor_s);
            let dark = self.theme.dark;
            let bg = self.theme.background_rgb;
            for offset in 0..visible {
                let idx = self.viewer.scroll_line + offset;
                if idx >= lines.len() {
                    break;
                }
                let line_no = (idx + 1) as u32;
                let focused = match (anchor_s, anchor_e) {
                    (Some(s), Some(e)) => line_no >= s && line_no <= e.max(s),
                    _ => false,
                };
                if focused {
                    canvas.fill_rect(left_w, cy, w - left_w, 20, mix_rgb(bg, accent, 48), 255);
                    canvas.fill_rect(left_w, cy, 3, 20, accent, 255);
                }
                let dim = !focused && self.dim_surrounding && anchor_s.is_some();
                let prefix = format!("{line_no:>4}  ");
                canvas.with_clip(code_x, cy, code_w, 20, |c| {
                    let nw = text.draw_text(
                        c,
                        code_x,
                        cy + 1,
                        &prefix,
                        12.0,
                        18.0,
                        if focused { accent } else { muted },
                        true,
                    );
                    let fallback;
                    let spans = match self.viewer.cached_line_spans(idx) {
                        Some(cached) => cached,
                        None => {
                            fallback = grammars.highlight_line(path_label, &lines[idx]);
                            &fallback
                        }
                    };
                    let mut lx = code_x + nw;
                    for span in spans {
                        if let Some(seg) = lines[idx].get(span.start..span.end) {
                            let base_col = token_color(span.kind, fg, muted, accent, dark);
                            let col = if dim {
                                mix_rgb(base_col, bg, 115)
                            } else {
                                base_col
                            };
                            lx += text.draw_text(c, lx, cy + 1, seg, 12.0, 18.0, col, true);
                        }
                    }
                });
                cy += 20;
            }
        }
        if self.question_composer_open {
            let qy = top + body_h - 46;
            canvas.fill_rect(left_w, qy, w - left_w, 46, surface, 255);
            canvas.draw_hline(left_w, qy, w - left_w, border, 255);
            let q_text = format!("Ask: {}{}", self.question_draft, self.ime_preedit);
            text.draw_text(canvas, left_w + 10, qy + 12, &q_text, 12.0, 18.0, fg, false);
            let submit = Rect {
                x: w - 70,
                y: qy + 10,
                w: 60,
                h: 26,
            };
            canvas.fill_rounded_rect(submit.x, submit.y, submit.w, submit.h, 4, accent, 255);
            text.draw_text(
                canvas,
                submit.x + 12,
                submit.y + 5,
                "Pin",
                11.0,
                16.0,
                self.theme.background_rgb,
                false,
            );
            self.hits.submit_question = submit;
        }
    }

    fn render_diff(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        top: i32,
        body_h: i32,
        w: i32,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let mut dy = top;
        if let Some(num) = self.selected_pr
            && self.starter_scope == StarterScopeKind::PullRequest
        {
            let strip_h = 30;
            canvas.fill_rect(0, dy, w, strip_h, surface, 255);
            canvas.draw_hline(0, dy + strip_h - 1, w, border, 255);
            let mut cx = 12;
            let header = format!("PR #{num} [{}]", ci_badge_label(self.pr_ci_rollup));
            cx += text.draw_text(
                canvas,
                cx,
                dy + 6,
                &header,
                11.0,
                16.0,
                ci_badge_color(self.pr_ci_rollup, accent, fg, muted),
                true,
            ) + 10;
            for check in self.pr_checks.iter().take(6) {
                let status = ci_badge_label(corvid_code_guide::scm::rollup_ci_status(
                    std::slice::from_ref(check),
                ));
                let pill = format!("[{status}] {}", check.name);
                let pw = text.measure_text(&pill, 10.0, true) + 12;
                if cx + pw > w - 10 {
                    break;
                }
                canvas.fill_rounded_rect(cx, dy + 5, pw, 20, 3, mix_rgb(surface, border, 60), 255);
                text.draw_text(canvas, cx + 6, dy + 7, &pill, 10.0, 14.0, fg, true);
                cx += pw + 6;
            }
            dy += strip_h;
        }

        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("workspace.diff");
        let rem_h = (top + body_h - dy).max(0);
        if let ViewerContent::Text { lines, .. } = &self.viewer.content {
            let visible = (rem_h / 20).max(1) as usize;
            let mut ly = dy + 4;
            for offset in 0..visible {
                let idx = self.viewer.scroll_line + offset;
                if idx >= lines.len() {
                    break;
                }
                let line = &lines[idx];
                let (bg_tint, col) = if line.starts_with('+') && !line.starts_with("+++") {
                    (Some(0x1f3a29u32), 0x86efacu32)
                } else if line.starts_with('-') && !line.starts_with("---") {
                    (Some(0x3f1d24u32), 0xfca5a5u32)
                } else if line.starts_with("@@") {
                    (Some(mix_rgb(surface, accent, 40)), accent)
                } else {
                    (None, fg)
                };
                if let Some(bg_col) = bg_tint {
                    canvas.fill_rect(0, ly, w, 20, bg_col, 255);
                }
                let prefix = format!("{:>4}  ", idx + 1);
                canvas.with_clip(10, ly, (w - 20).max(0), 20, |c| {
                    let nw = text.draw_text(c, 10, ly + 1, &prefix, 12.0, 18.0, muted, true);
                    let spans = grammars.highlight_line(path_label, line);
                    let mut lx = 10 + nw;
                    for span in spans {
                        if let Some(seg) = line.get(span.start..span.end) {
                            lx += text.draw_text(c, lx, ly + 1, seg, 12.0, 18.0, col, true);
                        }
                    }
                });
                ly += 20;
            }
        } else {
            text.draw_text(
                canvas,
                16,
                dy + 16,
                "No diff loaded.",
                12.0,
                18.0,
                muted,
                false,
            );
        }
    }

    fn render_questions(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        top: i32,
        w: i32,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let mut y = top + 16;
        let Some(session) = &self.session else {
            text.draw_text(
                canvas,
                20,
                y,
                "No active session.",
                13.0,
                18.0,
                muted,
                false,
            );
            return;
        };
        if session.questions.is_empty() {
            text.draw_text(canvas, 20, y, "No question pins yet. Press 'q' in Walkthrough view to ask about the active lines.", 13.0, 18.0, muted, false);
            return;
        }
        for pin in &session.questions {
            let badge = if pin.resolved { "[resolved]" } else { "[open]" };
            let line = format!(
                "{badge} {}:{} — {}",
                pin.relative_path, pin.start_line, pin.question
            );
            canvas.with_clip(20, y, w - 40, 22, |c| {
                text.draw_text(
                    c,
                    20,
                    y,
                    &line,
                    12.0,
                    18.0,
                    if pin.resolved { muted } else { fg },
                    false,
                );
            });
            y += 22;
            if let Some(ans) = &pin.answer {
                text.draw_text(canvas, 36, y, ans, 12.0, 18.0, accent, false);
                y += 22;
            }
        }
    }
}

pub fn call_scm_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    host: &HostClient,
    host_id: Option<Uuid>,
    method: &str,
    req: &Req,
) -> Result<Resp, String> {
    match host_id {
        Some(target) => host
            .call_service_json_on_host(target, SCM_PR_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
        None => host
            .call_service_json(SCM_PR_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
    }
}

fn ci_badge_label(status: CiRollupStatus) -> &'static str {
    match status {
        CiRollupStatus::Pass => "PASS",
        CiRollupStatus::Fail => "FAIL",
        CiRollupStatus::Pending => "PEND",
        CiRollupStatus::Unknown => "----",
    }
}

fn ci_badge_color(status: CiRollupStatus, accent: u32, fg: u32, muted: u32) -> u32 {
    match status {
        CiRollupStatus::Pass => 0x4ade80,
        CiRollupStatus::Fail => 0xf87171,
        CiRollupStatus::Pending => accent,
        CiRollupStatus::Unknown => {
            let _ = fg;
            muted
        }
    }
}

pub fn call_guide_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    host: &HostClient,
    host_id: Option<Uuid>,
    method: &str,
    req: &Req,
) -> Result<Resp, String> {
    match host_id {
        Some(target) => host
            .call_service_json_on_host(target, CODE_GUIDE_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
        None => host
            .call_service_json(CODE_GUIDE_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_code_guide::protocol::CodePointer;

    #[test]
    fn follow_detour_history_and_question_ime_rect_behave_correctly() {
        let ws = Uuid::new_v4();
        let theme = PaneThemePalette {
            background_rgb: 0x18181b,
            surface_rgb: 0x222228,
            foreground_rgb: 0xe4e4e7,
            muted_rgb: 0x9ca3af,
            accent_rgb: 0x60a5fa,
            border_rgb: 0x3f3f46,
            dark: true,
        };
        let mut model = CodeReaderModel::new(None, ws, theme, 800, 500, 1.0);
        assert!(
            model.ime_cursor_rect().is_some(),
            "starter mode exposes IME rect"
        );

        model.open_pointer("a.rs", 1, 5, Some("s1".into()), None);
        model.open_pointer("b.rs", 10, 12, Some("s2".into()), None);
        assert!(model.history_back(None));
        assert!(!model.following_agent);
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "a.rs");

        let spot = CodeSpotlight {
            session_id: Uuid::new_v4(),
            step_id: Some("s3".into()),
            target: CodePointer {
                relative_path: "c.rs".into(),
                start_line: 4,
                end_line: 6,
                anchor_text: None,
                label: None,
                git_ref: None,
                drifted: false,
                snap_delta: 0,
                file_modified: false,
            },
            explanation: None,
            dim_surrounding: true,
            updated_unix_ms: 1,
        };
        model.apply_spotlight(spot.clone(), None);
        assert_eq!(model.pending_spotlight, Some(spot));
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "a.rs");

        // Re-enabling follow in Walkthrough mode consumes pending spotlight.
        model.mode = ReaderMode::Walkthrough;
        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "f".into(),
                text: Some("f".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(model.following_agent);
        assert!(model.pending_spotlight.is_none());
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "c.rs");

        // Question composer exposes IME cursor rect.
        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "q".into(),
                text: Some("q".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(model.question_composer_open);
        assert!(model.ime_cursor_rect().is_some());
    }

    #[test]
    fn pr_picker_builds_pr_scope_and_renders_starter_and_diff_badges() {
        let ws = Uuid::new_v4();
        let theme = PaneThemePalette {
            background_rgb: 0x18181b,
            surface_rgb: 0x222228,
            foreground_rgb: 0xe4e4e7,
            muted_rgb: 0x9ca3af,
            accent_rgb: 0x60a5fa,
            border_rgb: 0x3f3f46,
            dark: true,
        };
        let mut model = CodeReaderModel::new(None, ws, theme, 800, 500, 1.0);
        assert!(!model.can_post_pr_comment);
        model.starter_scope = StarterScopeKind::PullRequest;
        model.pr_list = vec![PullRequestSummary {
            number: 1085,
            title: "Add PR picker".into(),
            author: "octocat".into(),
            head_ref: "feature/guided-code-reader".into(),
            base_ref: "main".into(),
            state: "OPEN".into(),
            is_draft: false,
            ci_status: CiRollupStatus::Pass,
        }];
        model.selected_pr = Some(1085);
        model.pr_ci_rollup = CiRollupStatus::Pass;
        model.pr_checks = vec![PrCheckItem {
            name: "clippy".into(),
            status: "COMPLETED".into(),
            conclusion: "SUCCESS".into(),
            details_url: None,
        }];

        let req = model.build_reading_request_payload();
        assert_eq!(
            req.scope,
            ReadingScope::PullRequest {
                number: 1085,
                title: Some("Add PR picker".into()),
            }
        );
        assert_eq!(model.status_summary(), "Code Reader · Starter (PR #1085)");

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 800 * 500 * 4];
        let opts_starter = model.render(&mut buf, 800 * 4, &mut text, &grammars);
        assert_eq!(
            opts_starter.status_summary.as_deref(),
            Some("Code Reader · Starter (PR #1085)")
        );

        model.mode = ReaderMode::Diff;
        model.viewer.content = ViewerContent::Text {
            lines: vec![
                "@@ -1,2 +1,3 @@".into(),
                "+let ok = true;".into(),
                "-let old = false;".into(),
            ],
            loaded_bytes: 50,
            total_bytes: 50,
            truncated: false,
        };
        let opts_diff = model.render(&mut buf, 800 * 4, &mut text, &grammars);
        assert_eq!(
            opts_diff.status_summary.as_deref(),
            Some("Code Reader · Diff PR #1085 [PASS]")
        );
    }
}
