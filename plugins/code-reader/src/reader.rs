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

use cosmic_text::Weight;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::markdown::{MarkdownBlock, parse_safe_markdown};
use crate::prompts::{PRESET_PROMPTS, build_guided_reading_prompt};
use crate::syntax::{GrammarPackRegistry, token_color};
use crate::ui::{
    ButtonVariant, ReaderShellLayout, UiRect, compute_reader_shell, compute_starter_card,
    draw_badge_pill, draw_button, draw_checkmark, draw_chevron_left, draw_chevron_right,
    draw_scrollbar, draw_segmented_pill,
};
use crate::viewer::{FileViewerModel, ViewerContent};

pub const CODE_READER_VIEW_KIND: &str = "code_reader";
const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";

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

#[derive(Clone, Debug, Default)]
struct HitMap {
    tab_starter: UiRect,
    tab_walkthrough: UiRect,
    tab_diff: UiRect,
    tab_questions: UiRect,
    follow_toggle: UiRect,
    banner_follow: Option<UiRect>,
    history_back: UiRect,
    history_fwd: UiRect,
    focus_agent: UiRect,
    scope_files: UiRect,
    scope_topic: UiRect,
    scope_diff: UiRect,
    scope_pr: UiRect,
    pr_rows: Vec<(UiRect, u64)>,
    launch_agent: UiRect,
    copy_prompt: UiRect,
    submit_question: UiRect,
    presets: Vec<(UiRect, usize)>,
    steps: Vec<(UiRect, String)>,
    jump_chips: Vec<(UiRect, String, u32, Option<u32>)>,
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
    last_ime_rect: Option<PanePixelRect>,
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
            last_ime_rect: None,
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
            if let Some(rect) = self.last_ime_rect {
                return Some(rect);
            }
            let shell = compute_reader_shell(
                self.width_px,
                self.height_px,
                self.pending_spotlight.is_some(),
                false,
                false,
            );
            let card = compute_starter_card(
                shell.body,
                self.starter_scope == StarterScopeKind::PullRequest,
            );
            return Some(PanePixelRect {
                x: (card.prompt_box.x + 12).max(0) as u32,
                y: (card.prompt_box.y + 12).max(0) as u32,
                width: 2,
                height: 18,
            });
        }
        if self.question_composer_open {
            if let Some(rect) = self.last_ime_rect {
                return Some(rect);
            }
            let shell = compute_reader_shell(
                self.width_px,
                self.height_px,
                self.pending_spotlight.is_some(),
                self.mode == ReaderMode::Walkthrough,
                true,
            );
            if let Some(cmp) = shell.composer {
                return Some(PanePixelRect {
                    x: (cmp.x + 20).max(0) as u32,
                    y: (cmp.y + 16).max(0) as u32,
                    width: 2,
                    height: 18,
                });
            }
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
        let shell = compute_reader_shell(
            self.width_px,
            self.height_px,
            self.pending_spotlight.is_some(),
            self.mode == ReaderMode::Walkthrough,
            self.mode == ReaderMode::Walkthrough && self.question_composer_open,
        );
        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let mut canvas = OffscreenCanvas::new(buf, self.width_px, self.height_px, stride_bytes);
        canvas.clear(bg);
        self.hits = HitMap::default();
        self.last_ime_rect = None;

        // Top bar
        let top_bar = shell.top_bar;
        canvas.fill_rect(top_bar.x, top_bar.y, top_bar.w, top_bar.h, surface, 255);
        canvas.draw_hline(top_bar.x, top_bar.y + top_bar.h - 1, top_bar.w, border, 255);

        // Leave breathing room on the far right for Desktop's floating pane close button (`×`).
        let mut rx = top_bar.x + top_bar.w - 34;
        let btn_y = top_bar.y + 8;
        let btn_h = 28;
        let mut right_limit = top_bar.x + top_bar.w - 12;

        if top_bar.w >= 460 {
            let focus_r = UiRect::new(rx - 58, btn_y, 58, btn_h);
            draw_button(
                &mut canvas,
                text_renderer,
                focus_r,
                "Agent",
                11.5,
                ButtonVariant::Ghost,
                &self.theme,
            );
            self.hits.focus_agent = focus_r;
            rx = focus_r.x - 6;

            let follow_label = if self.following_agent {
                "Follow"
            } else {
                "Detour"
            };
            let dot_col = if self.following_agent {
                0x4ade80
            } else {
                muted
            };
            let follow_bg = if self.following_agent {
                mix_rgb(surface, accent, 38)
            } else {
                mix_rgb(surface, bg, 60)
            };
            let follow_border = if self.following_agent {
                mix_rgb(border, accent, 120)
            } else {
                border
            };
            let follow_w =
                text_renderer.measure_text_weight(follow_label, 11.0, false, Weight::MEDIUM) + 28;
            let follow_r = UiRect::new(rx - follow_w, btn_y + 2, follow_w, 24);
            draw_badge_pill(
                &mut canvas,
                text_renderer,
                follow_r.x,
                follow_r.y,
                follow_r.h,
                follow_label,
                Some(dot_col),
                if self.following_agent { fg } else { muted },
                follow_bg,
                Some(follow_border),
                false,
            );
            self.hits.follow_toggle = follow_r;
            rx = follow_r.x - 8;

            if top_bar.w >= 560 {
                let fwd_r = UiRect::new(rx - 26, btn_y + 1, 26, 26);
                let back_r = UiRect::new(fwd_r.x - 30, btn_y + 1, 26, 26);
                let nav_bg = mix_rgb(surface, bg, 40);
                for nav_r in [back_r, fwd_r] {
                    canvas.fill_rounded_rect(nav_r.x, nav_r.y, nav_r.w, nav_r.h, 6, nav_bg, 255);
                    canvas.stroke_rounded_rect(
                        nav_r.x, nav_r.y, nav_r.w, nav_r.h, 6.0, 1.0, border, 255,
                    );
                }
                let can_back = !self.history.is_empty() && self.history_idx > 0;
                let can_fwd = self.history_idx + 1 < self.history.len();
                draw_chevron_left(&mut canvas, back_r, if can_back { fg } else { muted });
                draw_chevron_right(&mut canvas, fwd_r, if can_fwd { fg } else { muted });
                self.hits.history_back = back_r;
                self.hits.history_fwd = fwd_r;
                right_limit = back_r.x - 10;
            } else {
                right_limit = follow_r.x - 10;
            }
        }

        let avail_tabs_w = (right_limit - 12).max(120);
        let tab_labels: [&str; 4] = if avail_tabs_w < 300 {
            ["Start", "Tour", "Diff", "Ask"]
        } else {
            ["Starter", "Walkthrough", "Diff", "Questions"]
        };
        let tab_w = avail_tabs_w.min(340);
        let tabs_rect = UiRect::new(12, top_bar.y + 7, tab_w, 30);
        let active_tab = match self.mode {
            ReaderMode::Starter => 0,
            ReaderMode::Walkthrough => 1,
            ReaderMode::Diff => 2,
            ReaderMode::Questions => 3,
        };
        let tab_hits = draw_segmented_pill(
            &mut canvas,
            text_renderer,
            tabs_rect,
            &tab_labels,
            active_tab,
            11.5,
            &self.theme,
        );
        if tab_hits.len() == 4 {
            self.hits.tab_starter = tab_hits[0];
            self.hits.tab_walkthrough = tab_hits[1];
            self.hits.tab_diff = tab_hits[2];
            self.hits.tab_questions = tab_hits[3];
        }

        if let (Some(banner), Some(spot)) = (shell.banner, &self.pending_spotlight) {
            canvas.fill_rect(
                banner.x,
                banner.y,
                banner.w,
                banner.h,
                mix_rgb(surface, accent, 36),
                255,
            );
            canvas.draw_hline(
                banner.x,
                banner.y + banner.h - 1,
                banner.w,
                mix_rgb(border, accent, 90),
                255,
            );
            canvas.fill_circle(
                banner.x as f32 + 16.0,
                banner.y as f32 + banner.h as f32 * 0.5,
                3.5,
                accent,
                255,
            );
            let msg = format!(
                "Agent spotlight: {}:{}",
                spot.target.relative_path, spot.target.start_line
            );
            let btn = UiRect::new(banner.x + banner.w - 78, banner.y + 4, 66, 24);
            canvas.with_clip(
                banner.x + 26,
                banner.y,
                (btn.x - (banner.x + 34)).max(0),
                banner.h,
                |c| {
                    text_renderer.draw_text_weight(
                        c,
                        banner.x + 26,
                        banner.y + 8,
                        &msg,
                        11.5,
                        16.0,
                        fg,
                        true,
                        Weight::MEDIUM,
                    );
                },
            );
            draw_button(
                &mut canvas,
                text_renderer,
                btn,
                "Follow",
                11.0,
                ButtonVariant::Primary,
                &self.theme,
            );
            self.hits.banner_follow = Some(btn);
        }

        match self.mode {
            ReaderMode::Starter => {
                self.render_starter(&mut canvas, text_renderer, shell.body);
            }
            ReaderMode::Walkthrough => {
                self.render_walkthrough(&mut canvas, text_renderer, grammars, shell);
            }
            ReaderMode::Diff => {
                self.render_diff(&mut canvas, text_renderer, grammars, shell.body);
            }
            ReaderMode::Questions => {
                self.render_questions(&mut canvas, text_renderer, shell.body);
            }
        }

        // Status bar
        let status = shell.status_bar;
        canvas.fill_rect(status.x, status.y, status.w, status.h, surface, 255);
        canvas.draw_hline(status.x, status.y, status.w, border, 255);
        let status_text = if let Some(notice) = &self.notice {
            format!("{notice} · {}", self.status_summary())
        } else {
            format!(
                "{} · d dim · f follow · q ask · x done",
                self.status_summary()
            )
        };
        canvas.with_clip(12, status.y, (status.w - 24).max(0), status.h, |c| {
            text_renderer.draw_text(c, 12, status.y + 4, &status_text, 11.0, 17.0, muted, false);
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
        body: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let bg = self.theme.background_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let show_pr = self.starter_scope == StarterScopeKind::PullRequest;
        let layout = compute_starter_card(body, show_pr);
        let card = layout.card;
        let card_bg = mix_rgb(bg, surface, 210);
        let card_border = mix_rgb(border, fg, 18);
        canvas.fill_rounded_rect(card.x, card.y, card.w, card.h, 12, card_bg, 255);
        canvas.stroke_rounded_rect(card.x, card.y, card.w, card.h, 12.0, 1.0, card_border, 255);

        text.draw_text_weight(
            canvas,
            layout.title.x,
            layout.title.y,
            "Guided Code Reading",
            17.0,
            22.0,
            fg,
            false,
            Weight::SEMIBOLD,
        );
        text.draw_text_wrapped(
            canvas,
            layout.subtitle.x,
            layout.subtitle.y,
            layout.subtitle.w as f32,
            layout.subtitle.h as f32,
            "Choose scope, write an instruction, and launch your official CLI agent alongside this pane.",
            12.0,
            17.0,
            muted,
            false,
            Weight::NORMAL,
        );

        let scope_idx = match self.starter_scope {
            StarterScopeKind::Files => 0,
            StarterScopeKind::Topic => 1,
            StarterScopeKind::GitDiff => 2,
            StarterScopeKind::PullRequest => 3,
        };
        let scope_hits = draw_segmented_pill(
            canvas,
            text,
            layout.scope_bar,
            &["Files", "Topic", "Git Diff", "PR"],
            scope_idx,
            11.5,
            &self.theme,
        );
        if scope_hits.len() == 4 {
            self.hits.scope_files = scope_hits[0];
            self.hits.scope_topic = scope_hits[1];
            self.hits.scope_diff = scope_hits[2];
            self.hits.scope_pr = scope_hits[3];
        }

        if let Some(panel) = layout.pr_panel {
            let panel_bg = mix_rgb(bg, surface, 110);
            canvas.fill_rounded_rect(panel.x, panel.y, panel.w, panel.h, 8, panel_bg, 255);
            canvas.stroke_rounded_rect(panel.x, panel.y, panel.w, panel.h, 8.0, 1.0, border, 255);
            let inner = panel.inset(10);
            let mut ry = inner.y;
            let content_h = (inner.h - if self.can_post_pr_comment { 0 } else { 18 }).max(16);
            if let Some(err) = &self.pr_error {
                let err_col = if self.theme.dark { 0xfca5a5 } else { 0xb91c1c };
                text.draw_text_wrapped(
                    canvas,
                    inner.x,
                    ry,
                    inner.w as f32,
                    content_h as f32,
                    err,
                    11.0,
                    15.5,
                    err_col,
                    false,
                    Weight::NORMAL,
                );
            } else if self.pr_list.is_empty() {
                text.draw_text_wrapped(
                    canvas,
                    inner.x,
                    ry,
                    inner.w as f32,
                    content_h as f32,
                    "No open pull requests loaded from scm.pr.v1.",
                    11.5,
                    16.0,
                    muted,
                    false,
                    Weight::NORMAL,
                );
            } else {
                for pr in self.pr_list.iter().take(3) {
                    let row = UiRect::new(panel.x + 6, ry, (panel.w - 12).max(40), 24);
                    let selected = self.selected_pr == Some(pr.number);
                    if selected {
                        canvas.fill_rounded_rect(
                            row.x,
                            row.y,
                            row.w,
                            row.h,
                            6,
                            mix_rgb(surface, accent, 48),
                            255,
                        );
                    }
                    let dot_col = ci_badge_color(pr.ci_status, accent, fg, muted);
                    canvas.fill_circle(row.x as f32 + 10.0, row.y as f32 + 12.0, 3.2, dot_col, 255);
                    let draft = if pr.is_draft { " (draft)" } else { "" };
                    let num_label = format!("#{}{draft}", pr.number);
                    canvas.with_clip(row.x + 20, row.y, (row.w - 28).max(0), row.h, |c| {
                        let nw = text.draw_text_weight(
                            c,
                            row.x + 20,
                            row.y + 4,
                            &num_label,
                            11.5,
                            16.0,
                            if selected { accent } else { muted },
                            true,
                            Weight::MEDIUM,
                        );
                        text.draw_text(
                            c,
                            row.x + 26 + nw,
                            row.y + 4,
                            &pr.title,
                            11.5,
                            16.0,
                            fg,
                            false,
                        );
                    });
                    self.hits.pr_rows.push((row, pr.number));
                    ry += 26;
                }
            }
            if !self.can_post_pr_comment {
                canvas.with_clip(inner.x, panel.y + panel.h - 22, inner.w, 16, |c| {
                    text.draw_text(
                        c,
                        inner.x,
                        panel.y + panel.h - 22,
                        "Read-only PR mode (opt-in write.pr_comment not granted)",
                        10.5,
                        14.0,
                        muted,
                        false,
                    );
                });
            }
        }

        let prompt_box = layout.prompt_box;
        let input_bg = mix_rgb(bg, surface, 100);
        canvas.fill_rounded_rect(
            prompt_box.x,
            prompt_box.y,
            prompt_box.w,
            prompt_box.h,
            8,
            input_bg,
            255,
        );
        let focus_border = if !self.starter_instruction.is_empty() || !self.ime_preedit.is_empty() {
            mix_rgb(border, accent, 120)
        } else {
            border
        };
        canvas.stroke_rounded_rect(
            prompt_box.x,
            prompt_box.y,
            prompt_box.w,
            prompt_box.h,
            8.0,
            1.0,
            focus_border,
            255,
        );
        let p_inner = prompt_box.inset(12);
        let is_placeholder = self.starter_instruction.is_empty() && self.ime_preedit.is_empty();
        let displayed = if is_placeholder {
            "e.g. Explain how OSC 7577 resume tokens work end-to-end...".to_owned()
        } else {
            format!("{}{}", self.starter_instruction, self.ime_preedit)
        };
        let p_color = if is_placeholder { muted } else { fg };
        text.draw_text_wrapped(
            canvas,
            p_inner.x,
            p_inner.y,
            p_inner.w as f32,
            p_inner.h as f32,
            &displayed,
            12.5,
            18.0,
            p_color,
            false,
            Weight::NORMAL,
        );
        self.last_ime_rect = Some(PanePixelRect {
            x: p_inner.x.max(0) as u32,
            y: p_inner.y.max(0) as u32,
            width: 2,
            height: 18,
        });

        let mut px = layout.presets_row.x;
        let py = layout.presets_row.y;
        let p_right = layout.presets_row.x + layout.presets_row.w;
        for (idx, (label, _)) in PRESET_PROMPTS.iter().enumerate() {
            let est_w = text.measure_text_weight(label, 11.0, false, Weight::MEDIUM) + 16;
            if px + est_w > p_right {
                break;
            }
            let pw = draw_badge_pill(
                canvas,
                text,
                px,
                py,
                24,
                label,
                None,
                muted,
                mix_rgb(surface, bg, 60),
                Some(mix_rgb(border, surface, 80)),
                false,
            );
            self.hits.presets.push((UiRect::new(px, py, pw, 24), idx));
            px += pw + 6;
        }

        draw_button(
            canvas,
            text,
            layout.launch_btn,
            "Launch Paired Agent",
            12.0,
            ButtonVariant::Primary,
            &self.theme,
        );
        self.hits.launch_agent = layout.launch_btn;

        draw_button(
            canvas,
            text,
            layout.copy_btn,
            "Copy Prompt",
            12.0,
            ButtonVariant::Secondary,
            &self.theme,
        );
        self.hits.copy_prompt = layout.copy_btn;
    }

    fn render_walkthrough(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        shell: ReaderShellLayout,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let bg = self.theme.background_rgb;

        if let Some(sb) = shell.sidebar {
            let rail_bg = mix_rgb(bg, surface, 185);
            canvas.fill_rect(sb.x, sb.y, sb.w, sb.h, rail_bg, 255);
            canvas.draw_vline(sb.x + sb.w - 1, sb.y, sb.h, border, 255);

            let mut y = sb.y + 12;
            let active_step: Option<WalkthroughStep> = if let Some(session) = &self.session {
                let done = session.steps.iter().filter(|s| s.completed).count();
                let count_label = format!("{done}/{}", session.steps.len());
                let badge_w =
                    text.measure_text_weight(&count_label, 11.0, true, Weight::MEDIUM) + 16;
                draw_badge_pill(
                    canvas,
                    text,
                    sb.x + sb.w - badge_w - 10,
                    y - 1,
                    20,
                    &count_label,
                    None,
                    accent,
                    mix_rgb(rail_bg, accent, 38),
                    None,
                    true,
                );
                canvas.with_clip(sb.x + 12, y, (sb.w - badge_w - 28).max(0), 20, |c| {
                    text.draw_text_weight(
                        c,
                        sb.x + 12,
                        y,
                        &session.title,
                        13.0,
                        18.0,
                        fg,
                        false,
                        Weight::SEMIBOLD,
                    );
                });
                y += 28;
                for step in &session.steps {
                    if y + 28 > sb.y + sb.h {
                        break;
                    }
                    let is_active = self.active_step_id.as_deref() == Some(step.id.as_str());
                    let r = UiRect::new(sb.x + 8, y, sb.w - 16, 28);
                    if is_active {
                        canvas.fill_rounded_rect(
                            r.x,
                            r.y,
                            r.w,
                            r.h,
                            6,
                            mix_rgb(rail_bg, accent, 42),
                            255,
                        );
                        canvas.fill_rounded_rect(r.x, r.y + 6, 3, r.h - 12, 1, accent, 255);
                    }
                    let cb = UiRect::new(r.x + 8, r.y + 7, 14, 14);
                    if step.completed {
                        canvas.fill_rounded_rect(cb.x, cb.y, cb.w, cb.h, 4, accent, 255);
                        draw_checkmark(canvas, cb, bg);
                    } else {
                        canvas.stroke_rounded_rect(
                            cb.x,
                            cb.y,
                            cb.w,
                            cb.h,
                            4.0,
                            1.2,
                            if is_active { accent } else { muted },
                            255,
                        );
                    }
                    let label = format!("{}. {}", step.order, step.title);
                    canvas.with_clip(cb.x + cb.w + 8, r.y, (r.w - 34).max(0), r.h, |c| {
                        text.draw_text_weight(
                            c,
                            cb.x + cb.w + 8,
                            r.y + 6,
                            &label,
                            12.0,
                            16.0,
                            if is_active { fg } else { muted },
                            false,
                            if is_active {
                                Weight::SEMIBOLD
                            } else {
                                Weight::NORMAL
                            },
                        );
                    });
                    self.hits.steps.push((r, step.id.clone()));
                    y += 32;
                }
                session
                    .steps
                    .iter()
                    .find(|s| self.active_step_id.as_deref() == Some(s.id.as_str()))
                    .cloned()
            } else {
                text.draw_text_wrapped(
                    canvas,
                    sb.x + 14,
                    y,
                    (sb.w - 28) as f32,
                    48.0,
                    "Waiting for walkthrough session from agent...",
                    12.0,
                    17.0,
                    muted,
                    false,
                    Weight::NORMAL,
                );
                None
            };

            if let Some(step) = active_step {
                y += 8;
                canvas.draw_hline(sb.x + 12, y, sb.w - 24, border, 255);
                y += 12;
                let parsed = parse_safe_markdown(&step.markdown);
                let max_text_w = (sb.w - 24).max(40) as f32;
                for block in parsed.blocks.iter().take(12) {
                    let rem = (sb.y + sb.h - y - 32).max(0);
                    if rem < 16 {
                        break;
                    }
                    match block {
                        MarkdownBlock::Heading(s) => {
                            let h = text.draw_text_wrapped(
                                canvas,
                                sb.x + 12,
                                y,
                                max_text_w,
                                rem as f32,
                                s,
                                11.5,
                                16.0,
                                accent,
                                false,
                                Weight::SEMIBOLD,
                            );
                            y += h + 5;
                        }
                        MarkdownBlock::Paragraph(s) => {
                            let h = text.draw_text_wrapped(
                                canvas,
                                sb.x + 12,
                                y,
                                max_text_w,
                                rem as f32,
                                s,
                                11.5,
                                16.0,
                                fg,
                                false,
                                Weight::NORMAL,
                            );
                            y += h + 6;
                        }
                        MarkdownBlock::Bullet(s) => {
                            canvas.fill_circle(
                                sb.x as f32 + 16.0,
                                y as f32 + 8.0,
                                2.0,
                                accent,
                                255,
                            );
                            let h = text.draw_text_wrapped(
                                canvas,
                                sb.x + 24,
                                y,
                                (max_text_w - 12.0).max(20.0),
                                rem as f32,
                                s,
                                11.5,
                                16.0,
                                fg,
                                false,
                                Weight::NORMAL,
                            );
                            y += h + 4;
                        }
                        MarkdownBlock::CodeBlock(lines) => {
                            let snippet = lines.join("\n");
                            let est_h = ((lines.len().min(4) as i32) * 15 + 10).min(rem);
                            canvas.fill_rounded_rect(
                                sb.x + 10,
                                y,
                                sb.w - 20,
                                est_h,
                                5,
                                mix_rgb(bg, surface, 80),
                                255,
                            );
                            text.draw_text_wrapped(
                                canvas,
                                sb.x + 16,
                                y + 5,
                                (sb.w - 32).max(20) as f32,
                                (est_h - 10).max(12) as f32,
                                &snippet,
                                10.5,
                                15.0,
                                muted,
                                true,
                                Weight::NORMAL,
                            );
                            y += est_h + 6;
                        }
                    }
                }
                for chip in parsed.jump_chips.iter().take(6) {
                    if y + 26 > sb.y + sb.h {
                        break;
                    }
                    let est_w =
                        text.measure_text_weight(&chip.label, 11.0, true, Weight::MEDIUM) + 18;
                    let pw = draw_badge_pill(
                        canvas,
                        text,
                        sb.x + 12,
                        y,
                        22,
                        &chip.label,
                        None,
                        accent,
                        mix_rgb(rail_bg, accent, 38),
                        Some(mix_rgb(border, accent, 100)),
                        true,
                    );
                    let r = UiRect::new(sb.x + 12, y, pw.min(est_w.max(pw)), 22);
                    self.hits.jump_chips.push((
                        r,
                        chip.path.clone(),
                        chip.start_line,
                        chip.end_line,
                    ));
                    y += 27;
                }
            }
        } else if let Some(bc) = shell.breadcrumb {
            let bc_bg = mix_rgb(bg, surface, 185);
            canvas.fill_rect(bc.x, bc.y, bc.w, bc.h, bc_bg, 255);
            canvas.draw_hline(bc.x, bc.y + bc.h - 1, bc.w, border, 255);
            let label = if let Some(session) = &self.session {
                let done = session.steps.iter().filter(|s| s.completed).count();
                let active_title = session
                    .steps
                    .iter()
                    .find(|s| self.active_step_id.as_deref() == Some(s.id.as_str()))
                    .map(|s| format!("{}. {}", s.order, s.title))
                    .unwrap_or_else(|| session.title.clone());
                format!("{active_title}  ({done}/{})", session.steps.len())
            } else {
                "Waiting for walkthrough...".to_owned()
            };
            canvas.with_clip(bc.x + 12, bc.y, (bc.w - 24).max(0), bc.h, |c| {
                text.draw_text_weight(
                    c,
                    bc.x + 12,
                    bc.y + 7,
                    &label,
                    11.5,
                    16.0,
                    fg,
                    false,
                    Weight::MEDIUM,
                );
            });
        }

        // Right code viewport
        let code_area = shell.code_area;
        self.viewer.ensure_highlights(grammars);
        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("No file");
        let syntax_badge = grammars.badge_for_path(path_label);

        let header_h = 34;
        canvas.fill_rect(
            code_area.x,
            code_area.y,
            code_area.w,
            header_h,
            mix_rgb(bg, surface, 90),
            255,
        );
        canvas.draw_hline(
            code_area.x,
            code_area.y + header_h - 1,
            code_area.w,
            border,
            255,
        );
        let badge_w = text.measure_text_weight(&syntax_badge, 11.0, true, Weight::MEDIUM) + 16;
        let path_max_w = (code_area.w - badge_w - 32).max(20);
        if badge_w + 100 < code_area.w {
            draw_badge_pill(
                canvas,
                text,
                code_area.x + code_area.w - badge_w - 10,
                code_area.y + 7,
                20,
                &syntax_badge,
                None,
                accent,
                mix_rgb(surface, accent, 36),
                None,
                true,
            );
        }
        canvas.with_clip(code_area.x + 14, code_area.y, path_max_w, header_h, |c| {
            text.draw_text_weight(
                c,
                code_area.x + 14,
                code_area.y + 9,
                path_label,
                12.0,
                16.0,
                accent,
                true,
                Weight::MEDIUM,
            );
        });

        let code_x = code_area.x + 12;
        let code_y = code_area.y + header_h + 6;
        let code_h = (code_area.h - header_h - 10).max(0);
        let code_w = (code_area.w - 22).max(0);

        if let ViewerContent::Text { lines, .. } = &self.viewer.content {
            let visible = (code_h.max(20) / 20) as usize;
            let anchor_s = self.viewer.anchor_start;
            let anchor_e = self.viewer.anchor_end.or(anchor_s);
            let dark = self.theme.dark;
            let mut cy = code_y;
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
                    canvas.fill_rect(
                        code_area.x,
                        cy,
                        code_area.w,
                        20,
                        mix_rgb(bg, accent, 42),
                        255,
                    );
                    canvas.fill_rect(code_area.x, cy, 3, 20, accent, 255);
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
                                mix_rgb(base_col, bg, 118)
                            } else {
                                base_col
                            };
                            lx += text.draw_text(c, lx, cy + 1, seg, 12.0, 18.0, col, true);
                        }
                    }
                });
                cy += 20;
            }
            draw_scrollbar(
                canvas,
                code_area.x + code_area.w - 2,
                code_y,
                code_h,
                lines.len(),
                visible,
                self.viewer.scroll_line,
                muted,
            );
        }

        if let Some(cmp) = shell.composer {
            canvas.fill_rect(cmp.x, cmp.y, cmp.w, cmp.h, surface, 255);
            canvas.draw_hline(cmp.x, cmp.y, cmp.w, border, 255);
            let submit = UiRect::new(cmp.x + cmp.w - 72, cmp.y + 10, 60, 30);
            let field = UiRect::new(cmp.x + 12, cmp.y + 9, (submit.x - cmp.x - 20).max(60), 32);
            canvas.fill_rounded_rect(field.x, field.y, field.w, field.h, 8, bg, 255);
            canvas.stroke_rounded_rect(
                field.x,
                field.y,
                field.w,
                field.h,
                8.0,
                1.0,
                mix_rgb(border, accent, 120),
                255,
            );
            let is_empty = self.question_draft.is_empty() && self.ime_preedit.is_empty();
            let q_text = if is_empty {
                "Ask a question about the focused lines...".to_owned()
            } else {
                format!("{}{}", self.question_draft, self.ime_preedit)
            };
            canvas.with_clip(field.x + 10, field.y, (field.w - 20).max(0), field.h, |c| {
                text.draw_text(
                    c,
                    field.x + 10,
                    field.y + 8,
                    &q_text,
                    12.0,
                    16.0,
                    if is_empty { muted } else { fg },
                    false,
                );
            });
            self.last_ime_rect = Some(PanePixelRect {
                x: (field.x + 10).max(0) as u32,
                y: (field.y + 7).max(0) as u32,
                width: 2,
                height: 18,
            });
            draw_button(
                canvas,
                text,
                submit,
                "Pin",
                11.5,
                ButtonVariant::Primary,
                &self.theme,
            );
            self.hits.submit_question = submit;
        }
    }

    fn render_diff(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        body: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let mut dy = body.y;
        if let Some(num) = self.selected_pr
            && self.starter_scope == StarterScopeKind::PullRequest
        {
            let strip_h = 34;
            canvas.fill_rect(body.x, dy, body.w, strip_h, surface, 255);
            canvas.draw_hline(body.x, dy + strip_h - 1, body.w, border, 255);
            let mut cx = body.x + 12;
            let rollup_col = ci_badge_color(self.pr_ci_rollup, accent, fg, muted);
            let header = format!("PR #{num} {}", ci_badge_label(self.pr_ci_rollup));
            let hw = draw_badge_pill(
                canvas,
                text,
                cx,
                dy + 6,
                22,
                &header,
                Some(rollup_col),
                fg,
                mix_rgb(surface, rollup_col, 32),
                Some(mix_rgb(border, rollup_col, 110)),
                true,
            );
            cx += hw + 8;
            for check in self.pr_checks.iter().take(6) {
                let status_enum =
                    corvid_code_guide::scm::rollup_ci_status(std::slice::from_ref(check));
                let dot_col = ci_badge_color(status_enum, accent, fg, muted);
                let est_w = text.measure_text_weight(&check.name, 11.0, true, Weight::MEDIUM) + 28;
                if cx + est_w > body.x + body.w - 12 {
                    break;
                }
                let pw = draw_badge_pill(
                    canvas,
                    text,
                    cx,
                    dy + 6,
                    22,
                    &check.name,
                    Some(dot_col),
                    fg,
                    mix_rgb(surface, border, 45),
                    Some(border),
                    true,
                );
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
        let rem_h = (body.y + body.h - dy).max(0);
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
                    (Some(0x163826u32), 0x86efacu32)
                } else if line.starts_with('-') && !line.starts_with("---") {
                    (Some(0x3b181du32), 0xfca5a5u32)
                } else if line.starts_with("@@") {
                    (Some(mix_rgb(surface, accent, 38)), accent)
                } else {
                    (None, fg)
                };
                if let Some(bg_col) = bg_tint {
                    canvas.fill_rect(body.x, ly, body.w, 20, bg_col, 255);
                }
                let prefix = format!("{:>4}  ", idx + 1);
                canvas.with_clip(body.x + 10, ly, (body.w - 24).max(0), 20, |c| {
                    let nw =
                        text.draw_text(c, body.x + 10, ly + 1, &prefix, 12.0, 18.0, muted, true);
                    let spans = grammars.highlight_line(path_label, line);
                    let mut lx = body.x + 10 + nw;
                    for span in spans {
                        if let Some(seg) = line.get(span.start..span.end) {
                            lx += text.draw_text(c, lx, ly + 1, seg, 12.0, 18.0, col, true);
                        }
                    }
                });
                ly += 20;
            }
            draw_scrollbar(
                canvas,
                body.x + body.w - 2,
                dy + 4,
                (rem_h - 8).max(0),
                lines.len(),
                visible,
                self.viewer.scroll_line,
                muted,
            );
        } else {
            text.draw_text(
                canvas,
                body.x + 24,
                dy + 20,
                "No diff loaded.",
                12.5,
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
        body: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let card_max_w = (body.w - 32).clamp(160, 680);
        let card_x = body.x + ((body.w - card_max_w) / 2).max(16);
        let mut y = body.y + 20;

        let Some(session) = &self.session else {
            canvas.fill_rounded_rect(card_x, y, card_max_w, 88, 10, surface, 255);
            canvas.stroke_rounded_rect(card_x, y, card_max_w, 88, 10.0, 1.0, border, 255);
            text.draw_text_weight(
                canvas,
                card_x + 20,
                y + 18,
                "No active session",
                14.0,
                20.0,
                fg,
                false,
                Weight::SEMIBOLD,
            );
            text.draw_text_wrapped(
                canvas,
                card_x + 20,
                y + 46,
                (card_max_w - 40) as f32,
                34.0,
                "Start a guided reading session from Starter to pin questions on code lines.",
                12.0,
                17.0,
                muted,
                false,
                Weight::NORMAL,
            );
            return;
        };
        if session.questions.is_empty() {
            canvas.fill_rounded_rect(card_x, y, card_max_w, 88, 10, surface, 255);
            canvas.stroke_rounded_rect(card_x, y, card_max_w, 88, 10.0, 1.0, border, 255);
            text.draw_text_weight(
                canvas,
                card_x + 20,
                y + 18,
                "No pinned questions yet",
                14.0,
                20.0,
                fg,
                false,
                Weight::SEMIBOLD,
            );
            text.draw_text_wrapped(
                canvas,
                card_x + 20,
                y + 44,
                (card_max_w - 40) as f32,
                32.0,
                "Press 'q' in Walkthrough view to ask about the active lines.",
                12.0,
                17.0,
                muted,
                false,
                Weight::NORMAL,
            );
            return;
        }
        for pin in &session.questions {
            if y + 70 > body.y + body.h {
                break;
            }
            let has_ans = pin.answer.is_some();
            let card_h = if has_ans { 104 } else { 70 };
            canvas.fill_rounded_rect(card_x, y, card_max_w, card_h, 10, surface, 255);
            canvas.stroke_rounded_rect(card_x, y, card_max_w, card_h, 10.0, 1.0, border, 255);

            let dot_col = if pin.resolved { 0x4ade80 } else { accent };
            let badge = if pin.resolved { "resolved" } else { "open" };
            let bw = draw_badge_pill(
                canvas,
                text,
                card_x + 14,
                y + 12,
                20,
                badge,
                Some(dot_col),
                if pin.resolved { muted } else { fg },
                mix_rgb(surface, dot_col, 30),
                None,
                false,
            );
            let loc = format!("{}:{}", pin.relative_path, pin.start_line);
            draw_badge_pill(
                canvas,
                text,
                card_x + 14 + bw + 8,
                y + 12,
                20,
                &loc,
                None,
                accent,
                mix_rgb(surface, accent, 28),
                None,
                true,
            );
            text.draw_text_wrapped(
                canvas,
                card_x + 16,
                y + 40,
                (card_max_w - 32) as f32,
                24.0,
                &pin.question,
                12.5,
                17.0,
                fg,
                false,
                Weight::MEDIUM,
            );
            if let Some(ans) = &pin.answer {
                canvas.fill_rounded_rect(card_x + 16, y + 66, 3, 24, 1, accent, 255);
                text.draw_text_wrapped(
                    canvas,
                    card_x + 26,
                    y + 66,
                    (card_max_w - 42) as f32,
                    28.0,
                    ans,
                    12.0,
                    16.5,
                    muted,
                    false,
                    Weight::NORMAL,
                );
            }
            y += card_h + 12;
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
