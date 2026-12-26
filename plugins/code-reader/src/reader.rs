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
use cosmic_text::Weight;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::markdown::{MarkdownBlock, parse_safe_markdown};
use crate::prompts::{PRESET_PROMPTS, build_guided_reading_prompt};
use crate::syntax::{GrammarPackRegistry, token_color};
use crate::ui::{
    ButtonVariant, ReaderShellLayout, UiRect, compute_reader_shell, compute_starter_hero,
    draw_arrow_right, draw_badge_pill, draw_button, draw_checkmark, draw_chevron_down,
    draw_chevron_left, draw_chevron_right, draw_chevron_up, draw_close_x, draw_copy_icon,
    draw_pr_icon, draw_scrollbar, draw_sparkle_icon, draw_split_flip_icon, draw_swap_icon,
};
use crate::viewer::{FileViewerModel, ViewerContent};

pub const CODE_READER_VIEW_KIND: &str = "code_reader";
const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
const FOLD_BAR_H: i32 = 30;
const CODE_LINE_H: i32 = 22;
const DEFAULT_CONTEXT_LINES: usize = 3;
const EXPAND_STEP_LINES: usize = 20;

const SUGGESTIONS: &[(&str, &str, bool)] = &[
    (
        "Architecture overview",
        "Map the entry point, core state machine, key invariants, and tests in logical reading order.",
        false,
    ),
    (
        "Review git diff",
        "Walk through the current git diff in comprehension order, highlighting behavioral changes, risks, and missing tests.",
        true,
    ),
    (
        "Trace data flow",
        "Trace the end-to-end data flow step by step, pointing to exact lines and edge cases.",
        false,
    ),
    (
        "Audit edge cases",
        "Walk through error handling, boundary checks, and concurrency paths worth double-checking.",
        false,
    ),
];

fn default_agents() -> Vec<(String, String)> {
    vec![
        ("claude".to_owned(), "Claude Code".to_owned()),
        ("codex".to_owned(), "Codex".to_owned()),
        ("antigravity".to_owned(), "Antigravity".to_owned()),
    ]
}

fn short_agent_label(display_name: &str) -> &str {
    match display_name {
        "Claude Code" => "Claude",
        "Antigravity" => "Agy",
        other => other,
    }
}

fn clean_pr_error_text(raw: &str) -> String {
    let normalized = raw
        .replace("loginAlternatively", "login. Alternatively")
        .replace('\n', " ");
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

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
    // Stage 1: Hero Composer
    prompt_box: UiRect,
    pr_toggle: UiRect,
    pr_chip_detach: Option<UiRect>,
    pr_picker: Option<UiRect>,
    pr_picker_close: Option<UiRect>,
    pr_rows: Vec<(UiRect, u64)>,
    agent_pills: Vec<(UiRect, String)>,
    presets: Vec<(UiRect, usize)>,
    launch_agent: UiRect,
    copy_prompt: UiRect,
    setup_back: Option<UiRect>,
    // Stage 2: Companion header & overlays
    follow_toggle: UiRect,
    banner_follow: Option<UiRect>,
    history_back: UiRect,
    history_fwd: UiRect,
    layout_flip: UiRect,
    layout_swap: UiRect,
    setup_toggle: UiRect,
    fold_toggle: UiRect,
    diff_toggle: UiRect,
    steps_toggle: UiRect,
    questions_toggle: UiRect,
    // Expandable context fold bars
    fold_above_bar: Option<UiRect>,
    fold_above_plus: Option<UiRect>,
    fold_above_all: Option<UiRect>,
    fold_below_bar: Option<UiRect>,
    fold_below_plus: Option<UiRect>,
    fold_below_all: Option<UiRect>,
    // Steps popover & questions drawer
    steps_popover: Option<UiRect>,
    steps: Vec<(UiRect, String)>,
    jump_chips: Vec<(UiRect, String, u32, Option<u32>)>,
    question_input: Option<UiRect>,
    submit_question: UiRect,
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
    FlipSplitAxis,
    SwapPanes,
    ToggleStepCompleted { step_id: String, completed: bool },
}

pub struct CodeReaderModel {
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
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
    pub available_agents: Vec<(String, String)>,
    pub paired_agent_title: Option<String>,
    pub last_tab_auto_title: Option<String>,
    pub session_launched: bool,
    pub pr_picker_open: bool,
    pub pr_list: Vec<PullRequestSummary>,
    pub selected_pr: Option<u64>,
    pub pr_checks: Vec<PrCheckItem>,
    pub pr_ci_rollup: CiRollupStatus,
    pub pr_error: Option<String>,
    pub can_post_pr_comment: bool,
    pub focus_context_folded: bool,
    pub context_before: usize,
    pub context_after: usize,
    pub folded_scroll: usize,
    pub steps_drawer_open: bool,
    pub questions_drawer_open: bool,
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
            tab_id: Uuid::nil(),
            pane_id: Uuid::nil(),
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
            available_agents: default_agents(),
            paired_agent_title: None,
            last_tab_auto_title: None,
            session_launched: false,
            pr_picker_open: false,
            pr_list: Vec::new(),
            selected_pr: None,
            pr_checks: Vec::new(),
            pr_ci_rollup: CiRollupStatus::Unknown,
            pr_error: None,
            can_post_pr_comment: false,
            focus_context_folded: true,
            context_before: DEFAULT_CONTEXT_LINES,
            context_after: DEFAULT_CONTEXT_LINES,
            folded_scroll: 0,
            steps_drawer_open: false,
            questions_drawer_open: false,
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

    pub fn load_available_agents(&mut self, host: &HostClient) {
        #[derive(Deserialize)]
        struct ProviderSummary {
            id: String,
            display_name: String,
        }
        let resp: Result<Vec<ProviderSummary>, _> =
            host.call_service_json(AI_AGENTS_SERVICE_ID, "list_launchable_providers", &());
        if let Ok(list) = resp
            && !list.is_empty()
        {
            self.available_agents = list.into_iter().map(|p| (p.id, p.display_name)).collect();
            if !self
                .available_agents
                .iter()
                .any(|(id, _)| id == &self.starter_provider)
            {
                self.starter_provider = self.available_agents[0].0.clone();
            }
        }
    }

    pub fn choose_launch_target(
        width_px: u32,
        height_px: u32,
        scale_factor: f32,
    ) -> PaneLaunchTarget {
        let scale = scale_factor.max(1.0);
        let logical_w = width_px as f32 / scale;
        let logical_h = height_px as f32 / scale;
        if logical_w >= 900.0 && logical_w >= logical_h * 1.15 {
            // Wide viewport: [ AI CLI (left) | Code Reader (right) ]
            PaneLaunchTarget::SplitHorizontalBefore
        } else {
            // Narrow/portrait viewport (A안): [ Code Reader (top) / AI CLI (bottom) ]
            PaneLaunchTarget::SplitVertical
        }
    }

    pub fn compute_tab_auto_title(&self) -> Option<String> {
        if self.mode == ReaderMode::Starter && !self.session_launched && self.session.is_none() {
            return None;
        }
        let raw = if let Some(num) = self.selected_pr {
            let desc = self
                .pr_list
                .iter()
                .find(|pr| pr.number == num)
                .map(|pr| pr.title.trim())
                .filter(|t| !t.is_empty());
            match desc {
                Some(title) => format!("Read: PR #{num} · {title}"),
                None => format!("Read: PR #{num}"),
            }
        } else if let Some(title) = self
            .paired_agent_title
            .as_deref()
            .filter(|t| is_meaningful_session_title(t))
        {
            format!("Read: {}", title.trim())
        } else if let Some(title) = self
            .session
            .as_ref()
            .map(|s| s.title.trim())
            .filter(|t| !t.is_empty())
        {
            format!("Read: {title}")
        } else if let Some(snippet) = self
            .starter_instruction
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
        {
            format!("Read: {snippet}")
        } else {
            let agent = self
                .available_agents
                .iter()
                .find(|(id, _)| id == &self.starter_provider)
                .map(|(_, name)| name.as_str())
                .unwrap_or("Claude");
            format!("Read: {agent}")
        };
        let cleaned = sanitize_tab_title(&raw);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(truncate_chars_with_ellipsis(trimmed, 42))
    }

    pub fn sync_tab_auto_title(&mut self, instance_id: Uuid, host: &HostClient) {
        let next = self.compute_tab_auto_title();
        if next == self.last_tab_auto_title {
            return;
        }
        if let Some(title) = next.clone()
            && host
                .set_pane_tab_auto_title(instance_id, Some(title))
                .is_ok()
        {
            self.last_tab_auto_title = next;
        }
    }

    pub fn transition_after_launch(&mut self, host: &HostClient) {
        self.session_launched = true;
        self.pr_picker_open = false;
        self.steps_drawer_open = false;
        self.questions_drawer_open = false;
        self.question_composer_open = false;
        match self.starter_scope {
            StarterScopeKind::PullRequest => {
                self.mode = ReaderMode::Diff;
                if let Some(num) = self.selected_pr {
                    self.load_pr_diff(host, num);
                }
            }
            StarterScopeKind::GitDiff => {
                self.mode = ReaderMode::Diff;
                self.load_git_diff(host);
            }
            StarterScopeKind::Files | StarterScopeKind::Topic => {
                self.mode = ReaderMode::Walkthrough;
            }
        }
    }

    pub fn reset_fold_window(&mut self) {
        self.context_before = DEFAULT_CONTEXT_LINES;
        self.context_after = DEFAULT_CONTEXT_LINES;
        self.folded_scroll = 0;
    }

    /// Computes `(vis_start, vis_end, focus_start, focus_end)` 0-indexed line bounds when folded.
    pub fn folded_window(&self, total_lines: usize) -> Option<(usize, usize, usize, usize)> {
        if !self.focus_context_folded || total_lines == 0 {
            return None;
        }
        let start = self.viewer.anchor_start?;
        let end = self.viewer.anchor_end.unwrap_or(start).max(start);
        let focus_s = start.saturating_sub(1) as usize;
        if focus_s >= total_lines {
            return None;
        }
        let focus_e = (end.saturating_sub(1) as usize).min(total_lines - 1);
        let vis_start = focus_s.saturating_sub(self.context_before);
        let vis_end = focus_e
            .saturating_add(1)
            .saturating_add(self.context_after)
            .min(total_lines);
        Some((vis_start, vis_end, focus_s, focus_e))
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
        self.reset_fold_window();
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
        self.reset_fold_window();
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
        // `valid_launcher_argv` rejects control characters (including newlines).
        let argv_prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");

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
                    "prompt": argv_prompt,
                }),
            )
            .map_err(|e| format!("ai.agents.v1 unavailable: {e}"))?;

        let target = Self::choose_launch_target(self.width_px, self.height_px, self.scale_factor);
        host.launch_pane(PaneLaunchRequest {
            label: spec.display_name,
            argv: spec.argv,
            target,
            host_id: self.host_id,
            workspace_id: Some(self.workspace_id),
        })
        .map_err(|e| format!("failed to launch agent pane: {e}"))?;
        self.session_launched = true;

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
                self.pr_error = Some(clean_pr_error_text(&err));
                self.notice = Some("GitHub CLI not authenticated for PRs".to_owned());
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
            PaneInput::Scroll {
                delta_x,
                delta_y,
                x,
                y,
                pixel_delta,
                modifiers,
            } => {
                let step = if delta_y.abs() >= 1.0 {
                    (delta_y.abs() / 16.0).ceil().max(1.0) as usize
                } else {
                    1
                };
                if self.mode == ReaderMode::Walkthrough
                    && self.focus_context_folded
                    && self.viewer.anchor_start.is_some()
                {
                    if delta_y > 0.0 {
                        self.folded_scroll = self.folded_scroll.saturating_sub(step);
                    } else if delta_y < 0.0 {
                        self.folded_scroll = self.folded_scroll.saturating_add(step);
                    }
                    return ReaderAction::Redraw;
                }
                let _ = self.viewer.handle_input(PaneInput::Scroll {
                    delta_x,
                    delta_y,
                    x,
                    y,
                    pixel_delta,
                    modifiers,
                });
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
                if self.question_composer_open || self.questions_drawer_open {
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
        if self.mode == ReaderMode::Starter {
            return self.handle_starter_click(x, y);
        }

        // Steps popover intercepts clicks when open.
        if self.steps_drawer_open {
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
                        self.steps_drawer_open = false;
                        self.mode = ReaderMode::Walkthrough;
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
                    self.steps_drawer_open = false;
                    self.mode = ReaderMode::Walkthrough;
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
            if let Some(pop) = self.hits.steps_popover
                && pop.contains(x, y)
            {
                return ReaderAction::None;
            }
            if !self.hits.steps_toggle.contains(x, y) {
                self.steps_drawer_open = false;
                return ReaderAction::Redraw;
            }
        }

        // Header controls
        if self.hits.steps_toggle.contains(x, y) {
            self.steps_drawer_open = !self.steps_drawer_open;
            return ReaderAction::Redraw;
        }
        if self.hits.diff_toggle.contains(x, y) {
            if self.mode == ReaderMode::Diff {
                self.mode = ReaderMode::Walkthrough;
                return ReaderAction::Redraw;
            }
            self.mode = ReaderMode::Diff;
            if self.starter_scope == StarterScopeKind::PullRequest
                && let Some(num) = self.selected_pr
            {
                return ReaderAction::LoadPrDiff(num);
            }
            return ReaderAction::LoadDiff;
        }
        if self.hits.fold_toggle.contains(x, y) {
            self.focus_context_folded = !self.focus_context_folded;
            if !self.focus_context_folded {
                self.viewer.scroll_to_anchor();
            } else {
                self.folded_scroll = 0;
            }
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
        if self.hits.layout_flip.contains(x, y) {
            return ReaderAction::FlipSplitAxis;
        }
        if self.hits.layout_swap.contains(x, y) {
            return ReaderAction::SwapPanes;
        }
        if self.hits.questions_toggle.contains(x, y) {
            let next = !self.questions_drawer_open && self.mode != ReaderMode::Questions;
            self.questions_drawer_open = next;
            self.question_composer_open = next;
            if !next && self.mode == ReaderMode::Questions {
                self.mode = ReaderMode::Walkthrough;
            }
            return ReaderAction::Redraw;
        }
        if self.hits.setup_toggle.contains(x, y) {
            self.steps_drawer_open = false;
            self.questions_drawer_open = false;
            self.question_composer_open = false;
            self.mode = ReaderMode::Starter;
            return ReaderAction::Redraw;
        }

        // Fold expansion bars
        if let Some(all_btn) = self.hits.fold_above_all
            && all_btn.contains(x, y)
        {
            self.focus_context_folded = false;
            self.viewer.scroll_to_anchor();
            return ReaderAction::Redraw;
        }
        if let Some(plus_btn) = self.hits.fold_above_plus
            && plus_btn.contains(x, y)
        {
            self.context_before = self.context_before.saturating_add(EXPAND_STEP_LINES);
            return ReaderAction::Redraw;
        }
        if let Some(bar) = self.hits.fold_above_bar
            && bar.contains(x, y)
        {
            self.context_before = self.context_before.saturating_add(EXPAND_STEP_LINES);
            return ReaderAction::Redraw;
        }
        if let Some(all_btn) = self.hits.fold_below_all
            && all_btn.contains(x, y)
        {
            self.focus_context_folded = false;
            self.viewer.scroll_to_anchor();
            return ReaderAction::Redraw;
        }
        if let Some(plus_btn) = self.hits.fold_below_plus
            && plus_btn.contains(x, y)
        {
            self.context_after = self.context_after.saturating_add(EXPAND_STEP_LINES);
            return ReaderAction::Redraw;
        }
        if let Some(bar) = self.hits.fold_below_bar
            && bar.contains(x, y)
        {
            self.context_after = self.context_after.saturating_add(EXPAND_STEP_LINES);
            return ReaderAction::Redraw;
        }

        if (self.questions_drawer_open || self.question_composer_open)
            && self.hits.submit_question.contains(x, y)
        {
            return ReaderAction::SubmitQuestion;
        }
        if let Some(input_r) = self.hits.question_input
            && input_r.contains(x, y)
        {
            self.question_composer_open = true;
            return ReaderAction::Redraw;
        }
        ReaderAction::None
    }

    fn handle_starter_click(&mut self, x: f32, y: f32) -> ReaderAction {
        if let Some(detach) = self.hits.pr_chip_detach
            && detach.contains(x, y)
        {
            self.selected_pr = None;
            self.pr_checks.clear();
            self.pr_ci_rollup = CiRollupStatus::Unknown;
            self.starter_scope = StarterScopeKind::Topic;
            return ReaderAction::Redraw;
        }
        if let Some(close) = self.hits.pr_picker_close
            && close.contains(x, y)
        {
            self.pr_picker_open = false;
            return ReaderAction::Redraw;
        }
        if self.hits.pr_toggle.contains(x, y) {
            self.pr_picker_open = !self.pr_picker_open;
            if self.pr_picker_open {
                return ReaderAction::LoadPrList;
            }
            return ReaderAction::Redraw;
        }
        if self.pr_picker_open {
            for (rect, num) in self.hits.pr_rows.clone() {
                if rect.contains(x, y) {
                    self.selected_pr = Some(num);
                    self.starter_scope = StarterScopeKind::PullRequest;
                    self.pr_picker_open = false;
                    if let Some(pr) = self.pr_list.iter().find(|p| p.number == num) {
                        self.pr_ci_rollup = pr.ci_status;
                    }
                    return ReaderAction::LoadPrChecks(num);
                }
            }
        }
        for (rect, id) in self.hits.agent_pills.clone() {
            if rect.contains(x, y) {
                self.starter_provider = id;
                return ReaderAction::Redraw;
            }
        }
        if self.hits.launch_agent.contains(x, y) {
            return ReaderAction::LaunchPairedAgent;
        }
        if self.hits.copy_prompt.contains(x, y) {
            return ReaderAction::CopyStarterPrompt;
        }
        if let Some(back) = self.hits.setup_back
            && back.contains(x, y)
        {
            self.pr_picker_open = false;
            self.mode = ReaderMode::Walkthrough;
            return ReaderAction::Redraw;
        }
        for (rect, idx) in &self.hits.presets {
            if rect.contains(x, y) {
                let (_, prompt, is_git_diff) = SUGGESTIONS[*idx];
                self.starter_instruction = prompt.to_owned();
                if self.selected_pr.is_none() {
                    self.starter_scope = if is_git_diff {
                        StarterScopeKind::GitDiff
                    } else {
                        StarterScopeKind::Topic
                    };
                }
                return ReaderAction::Redraw;
            }
        }
        if self.pr_picker_open
            && let Some(picker) = self.hits.pr_picker
            && !picker.contains(x, y)
            && !self.hits.prompt_box.contains(x, y)
        {
            self.pr_picker_open = false;
            return ReaderAction::Redraw;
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
                "escape" if self.pr_picker_open => {
                    self.pr_picker_open = false;
                    return ReaderAction::Redraw;
                }
                "escape" if self.session.is_some() => {
                    self.mode = ReaderMode::Walkthrough;
                    return ReaderAction::Redraw;
                }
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

        if self.question_composer_open || self.questions_drawer_open {
            match key {
                "escape" => {
                    self.question_composer_open = false;
                    self.questions_drawer_open = false;
                    if self.mode == ReaderMode::Questions {
                        self.mode = ReaderMode::Walkthrough;
                    }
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

        if key == "escape" && self.steps_drawer_open {
            self.steps_drawer_open = false;
            return ReaderAction::Redraw;
        }

        match key {
            "d" => {
                self.dim_surrounding = !self.dim_surrounding;
                ReaderAction::Redraw
            }
            "e" => {
                self.focus_context_folded = !self.focus_context_folded;
                if !self.focus_context_folded {
                    self.viewer.scroll_to_anchor();
                } else {
                    self.folded_scroll = 0;
                }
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
            "o" => {
                if self.session.is_some() {
                    self.steps_drawer_open = !self.steps_drawer_open;
                    ReaderAction::Redraw
                } else {
                    ReaderAction::None
                }
            }
            "q" => {
                self.questions_drawer_open = true;
                self.question_composer_open = true;
                self.steps_drawer_open = false;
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
            let shell = compute_reader_shell(self.width_px, self.height_px, false, false, false);
            let hero =
                compute_starter_hero(shell.body, self.selected_pr.is_some(), self.pr_picker_open);
            return Some(PanePixelRect {
                x: (hero.prompt_area.x + 18).max(0) as u32,
                y: (hero.prompt_area.y + 14).max(0) as u32,
                width: 2,
                height: 20,
            });
        }
        if self.question_composer_open || self.questions_drawer_open {
            if let Some(rect) = self.last_ime_rect {
                return Some(rect);
            }
            let shell = compute_reader_shell(
                self.width_px,
                self.height_px,
                true,
                self.pending_spotlight.is_some(),
                true,
            );
            if let Some(drw) = shell.questions_drawer {
                return Some(PanePixelRect {
                    x: (drw.x + 24).max(0) as u32,
                    y: (drw.y + drw.h - 36).max(0) as u32,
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
        let is_starter = self.mode == ReaderMode::Starter;
        let show_q_drawer = !is_starter
            && (self.questions_drawer_open
                || self.question_composer_open
                || self.mode == ReaderMode::Questions);
        let shell = compute_reader_shell(
            self.width_px,
            self.height_px,
            !is_starter,
            !is_starter && self.pending_spotlight.is_some(),
            show_q_drawer,
        );

        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let muted = self.theme.muted_rgb;
        let border = self.theme.border_rgb;

        let mut canvas = OffscreenCanvas::new(buf, self.width_px, self.height_px, stride_bytes);
        canvas.clear(bg);
        self.hits = HitMap::default();
        self.last_ime_rect = None;

        if is_starter {
            self.render_starter(&mut canvas, text_renderer, shell.body);
        } else {
            if let Some(top_bar) = shell.top_bar {
                self.render_companion_header(&mut canvas, text_renderer, grammars, top_bar);
            }
            if let (Some(banner), Some(spot)) = (shell.banner, self.pending_spotlight.clone()) {
                self.render_spotlight_banner(&mut canvas, text_renderer, banner, &spot);
            }
            match self.mode {
                ReaderMode::Diff => {
                    self.render_diff(&mut canvas, text_renderer, grammars, shell.code_area);
                }
                _ => {
                    self.render_code_companion(
                        &mut canvas,
                        text_renderer,
                        grammars,
                        shell.code_area,
                    );
                }
            }
            if self.steps_drawer_open && self.session.is_some() {
                self.render_steps_popover(&mut canvas, text_renderer, shell);
            }
            if let Some(drawer) = shell.questions_drawer {
                self.render_questions_drawer(&mut canvas, text_renderer, drawer);
            }
            if let Some(status) = shell.status_bar {
                canvas.fill_rect(status.x, status.y, status.w, status.h, surface, 255);
                canvas.draw_hline(status.x, status.y, status.w, border, 255);
                let status_text = if let Some(notice) = &self.notice {
                    format!("{notice} · {}", self.status_summary())
                } else {
                    format!(
                        "{} · e full/focus · o steps · q ask · f follow · d dim",
                        self.status_summary()
                    )
                };
                canvas.with_clip(12, status.y, (status.w - 24).max(0), status.h, |c| {
                    text_renderer.draw_text(
                        c,
                        12,
                        status.y + 4,
                        &status_text,
                        10.5,
                        16.0,
                        muted,
                        false,
                    );
                });
            }
        }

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
        let dark = self.theme.dark;

        let has_pr = self.selected_pr.is_some();
        let show_picker = self.pr_picker_open;
        let hero = compute_starter_hero(body, has_pr, show_picker);

        // Atmospheric aurora radial blooms behind the hero & composer
        let glow_cx = body.x as f32 + body.w as f32 * 0.5;
        let glow_cy = hero.composer.y as f32 + 12.0;
        let primary_alpha = if dark { 42 } else { 24 };
        let secondary_alpha = if dark { 28 } else { 14 };
        canvas.fill_radial_glow(
            glow_cx - (body.w as f32 * 0.08),
            glow_cy - 34.0,
            (body.w as f32 * 0.44).clamp(180.0, 520.0),
            (body.h as f32 * 0.34).clamp(120.0, 320.0),
            accent,
            primary_alpha,
        );
        canvas.fill_radial_glow(
            glow_cx + (body.w as f32 * 0.14),
            glow_cy + 38.0,
            (body.w as f32 * 0.34).clamp(140.0, 420.0),
            (body.h as f32 * 0.28).clamp(100.0, 260.0),
            0x6366f1,
            secondary_alpha,
        );

        // Optional subtle back link when returning to Setup during an active session
        if self.session.is_some() {
            let back_r = UiRect::new(body.x + 16, body.y + 14, 72, 26);
            canvas.fill_rounded_rect(back_r.x, back_r.y, back_r.w, back_r.h, 7, surface, 180);
            canvas.stroke_rounded_rect(
                back_r.x, back_r.y, back_r.w, back_r.h, 7.0, 1.0, border, 200,
            );
            draw_chevron_left(
                canvas,
                UiRect::new(back_r.x + 8, back_r.y + 6, 14, 14),
                muted,
            );
            text.draw_text_weight(
                canvas,
                back_r.x + 26,
                back_r.y + 6,
                "Back",
                11.5,
                15.0,
                fg,
                false,
                Weight::MEDIUM,
            );
            self.hits.setup_back = Some(back_r);
        }

        // Luminous centered icon badge
        let b = hero.hero_badge;
        canvas.draw_soft_shadow(
            b.x,
            b.y,
            b.w,
            b.h,
            11,
            10,
            4,
            accent,
            if dark { 42 } else { 20 },
        );
        canvas.fill_linear_gradient_rounded_rect(
            b.x,
            b.y,
            b.w,
            b.h,
            11,
            false,
            mix_rgb(surface, accent, 72),
            255,
            mix_rgb(surface, bg, 40),
            255,
        );
        canvas.stroke_rounded_rect(
            b.x,
            b.y,
            b.w,
            b.h,
            11.0,
            1.0,
            mix_rgb(border, accent, 145),
            255,
        );
        canvas.draw_top_specular_edge(b.x, b.y, b.w, 10, 0xffffff, if dark { 75 } else { 150 });
        draw_sparkle_icon(canvas, b.inset(8), accent);

        // Hero headline & subtle 1-line subtitle
        let headline = "What would you like to read?";
        let h_size = if body.w < 460 { 19.0 } else { 23.0 };
        let hw = text.measure_text_weight(headline, h_size, false, Weight::SEMIBOLD);
        let hx = hero.hero_title.x + ((hero.hero_title.w - hw) / 2).max(0);
        canvas.with_clip(
            hero.hero_title.x,
            hero.hero_title.y,
            hero.hero_title.w,
            hero.hero_title.h,
            |c| {
                text.draw_text_weight(
                    c,
                    hx,
                    hero.hero_title.y + 2,
                    headline,
                    h_size,
                    28.0,
                    fg,
                    false,
                    Weight::SEMIBOLD,
                );
            },
        );

        let subtitle = "Your AI CLI opens on the left beside a live code view.";
        let sw = text.measure_text(subtitle, 12.5, false);
        if sw <= hero.hero_subtitle.w {
            let sx = hero.hero_subtitle.x + (hero.hero_subtitle.w - sw) / 2;
            text.draw_text(
                canvas,
                sx,
                hero.hero_subtitle.y + 2,
                subtitle,
                12.5,
                18.0,
                mix_rgb(muted, bg, 30),
                false,
            );
        } else {
            text.draw_text_wrapped(
                canvas,
                hero.hero_subtitle.x,
                hero.hero_subtitle.y,
                hero.hero_subtitle.w as f32,
                28.0,
                subtitle,
                11.5,
                15.0,
                mix_rgb(muted, bg, 30),
                false,
                Weight::NORMAL,
            );
        }

        // Elevated Hero Composer card
        let c = hero.composer;
        let c_radius = 16;
        let c_top = mix_rgb(surface, fg, if dark { 12 } else { 6 });
        let c_bot = mix_rgb(bg, surface, if dark { 215 } else { 245 });
        let has_prompt = !self.starter_instruction.is_empty() || !self.ime_preedit.is_empty();
        let c_border = if has_prompt {
            mix_rgb(border, accent, 125)
        } else {
            mix_rgb(border, fg, if dark { 22 } else { 10 })
        };
        canvas.draw_soft_shadow(
            c.x,
            c.y,
            c.w,
            c.h,
            c_radius,
            18,
            10,
            0x000000,
            if dark { 88 } else { 26 },
        );
        canvas.fill_linear_gradient_rounded_rect(
            c.x, c.y, c.w, c.h, c_radius, false, c_top, 255, c_bot, 255,
        );
        canvas.stroke_rounded_rect(c.x, c.y, c.w, c.h, c_radius as f32, 1.0, c_border, 255);
        canvas.draw_top_specular_edge(
            c.x,
            c.y,
            c.w,
            c_radius,
            0xffffff,
            if dark { 42 } else { 120 },
        );

        // Optional attached PR chip row inside composer
        if let (Some(chip_row), Some(num)) = (hero.pr_chip_row, self.selected_pr) {
            let pr_title = self
                .pr_list
                .iter()
                .find(|p| p.number == num)
                .map(|p| p.title.as_str())
                .unwrap_or("Pull Request");
            let dot_col = ci_badge_color(self.pr_ci_rollup, accent, fg, muted);
            let label = format!("#{num}  {pr_title}");
            let max_chip_w = (chip_row.w - 4).max(80);
            let est_w = (text.measure_text_weight(&label, 11.5, false, Weight::MEDIUM) + 58)
                .min(max_chip_w);
            let chip = UiRect::new(chip_row.x, chip_row.y + 2, est_w, 24);
            let chip_bg = mix_rgb(surface, accent, 38);
            let chip_border = mix_rgb(border, accent, 120);
            canvas.fill_rounded_rect(chip.x, chip.y, chip.w, chip.h, 12, chip_bg, 255);
            canvas.stroke_rounded_rect(chip.x, chip.y, chip.w, chip.h, 12.0, 1.0, chip_border, 255);
            draw_pr_icon(canvas, UiRect::new(chip.x + 7, chip.y + 5, 14, 14), accent);
            canvas.fill_circle(
                chip.x as f32 + 27.0,
                chip.y as f32 + 12.0,
                2.8,
                dot_col,
                255,
            );
            let close_r = UiRect::new(chip.x + chip.w - 22, chip.y + 3, 18, 18);
            canvas.with_clip(
                chip.x + 34,
                chip.y,
                (close_r.x - (chip.x + 36)).max(0),
                chip.h,
                |cv| {
                    text.draw_text_weight(
                        cv,
                        chip.x + 34,
                        chip.y + 5,
                        &label,
                        11.5,
                        15.0,
                        fg,
                        false,
                        Weight::MEDIUM,
                    );
                },
            );
            draw_close_x(canvas, close_r, muted);
            self.hits.pr_chip_detach = Some(close_r);
        }

        // Spacious prompt input area
        let pa = hero.prompt_area;
        let inner_x = pa.x + 18;
        let inner_y = pa.y + 14;
        let inner_w = (pa.w - 36).max(40);
        let inner_h = (pa.h - 24).max(20);
        self.hits.prompt_box = pa;

        let is_placeholder = !has_prompt;
        let displayed = if is_placeholder {
            "Describe a feature, file, or diff to explore...".to_owned()
        } else {
            format!("{}{}", self.starter_instruction, self.ime_preedit)
        };
        let prompt_col = if is_placeholder {
            mix_rgb(muted, bg, 50)
        } else {
            fg
        };
        // Thin glowing caret accent indicator
        if is_placeholder {
            canvas.fill_rounded_rect(inner_x, inner_y + 2, 2, 18, 1, accent, 210);
        }
        let text_x = if is_placeholder { inner_x + 8 } else { inner_x };
        let text_w = if is_placeholder {
            (inner_w - 8).max(20)
        } else {
            inner_w
        };
        text.draw_text_wrapped(
            canvas,
            text_x,
            inner_y,
            text_w as f32,
            inner_h as f32,
            &displayed,
            13.5,
            20.0,
            prompt_col,
            false,
            Weight::NORMAL,
        );
        self.last_ime_rect = Some(PanePixelRect {
            x: text_x.max(0) as u32,
            y: inner_y.max(0) as u32,
            width: 2,
            height: 20,
        });

        // Subtle inner hairline above integrated bottom toolbar
        let tb = hero.toolbar;
        canvas.draw_hline(
            c.x + 14,
            tb.y,
            (c.w - 28).max(0),
            mix_rgb(border, bg, 80),
            255,
        );

        // Right toolbar actions: Copy + luminous gradient Start ->
        let start_w = 88;
        let start_r = UiRect::new(tb.x + tb.w - 12 - start_w, tb.y + 9, start_w, 30);
        canvas.draw_soft_shadow(
            start_r.x,
            start_r.y,
            start_r.w,
            start_r.h,
            9,
            8,
            2,
            accent,
            if dark { 52 } else { 28 },
        );
        let start_top = mix_rgb(accent, 0xffffff, if dark { 42 } else { 24 });
        let start_bot = mix_rgb(accent, 0x3b82f6, if dark { 60 } else { 40 });
        canvas.fill_linear_gradient_rounded_rect(
            start_r.x, start_r.y, start_r.w, start_r.h, 9, false, start_top, 255, start_bot, 255,
        );
        canvas.draw_top_specular_edge(start_r.x, start_r.y, start_r.w, 9, 0xffffff, 110);
        let start_fg = if dark { bg } else { 0xffffff };
        text.draw_text_weight(
            canvas,
            start_r.x + 18,
            start_r.y + 7,
            "Start",
            12.0,
            16.0,
            start_fg,
            false,
            Weight::SEMIBOLD,
        );
        draw_arrow_right(
            canvas,
            UiRect::new(start_r.x + start_r.w - 26, start_r.y + 7, 16, 16),
            start_fg,
        );
        self.hits.launch_agent = start_r;

        let show_copy_text = tb.w >= 430;
        let copy_w = if show_copy_text { 68 } else { 30 };
        let copy_r = UiRect::new(start_r.x - 8 - copy_w, tb.y + 9, copy_w, 30);
        canvas.fill_rounded_rect(
            copy_r.x,
            copy_r.y,
            copy_r.w,
            copy_r.h,
            8,
            mix_rgb(surface, fg, 8),
            180,
        );
        if show_copy_text {
            draw_copy_icon(
                canvas,
                UiRect::new(copy_r.x + 9, copy_r.y + 7, 16, 16),
                muted,
            );
            text.draw_text_weight(
                canvas,
                copy_r.x + 29,
                copy_r.y + 8,
                "Copy",
                11.5,
                15.0,
                muted,
                false,
                Weight::MEDIUM,
            );
        } else {
            draw_copy_icon(canvas, copy_r.inset(7), muted);
        }
        self.hits.copy_prompt = copy_r;

        // Left toolbar: inline Agent capsule + optional PR attachment button
        let left_limit = copy_r.x - 8;
        let mut tx = tb.x + 12;
        let ty = tb.y + 11;
        let pill_h = 26;

        let agents = self.available_agents.clone();
        for (id, display) in agents {
            let label = short_agent_label(&display);
            let selected = self.starter_provider == id;
            let dot_w = if selected { 11 } else { 0 };
            let tw = text.measure_text_weight(
                label,
                11.5,
                false,
                if selected {
                    Weight::SEMIBOLD
                } else {
                    Weight::MEDIUM
                },
            );
            let pw = tw + dot_w + 18;
            if tx + pw > left_limit - 54 {
                break;
            }
            let r = UiRect::new(tx, ty, pw, pill_h);
            if selected {
                let active_bg = mix_rgb(surface, accent, 38);
                let active_border = mix_rgb(border, accent, 110);
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 13, active_bg, 255);
                canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 13.0, 1.0, active_border, 255);
                canvas.fill_circle(r.x as f32 + 11.0, r.y as f32 + 13.0, 3.0, accent, 255);
            }
            text.draw_text_weight(
                canvas,
                r.x + 9 + dot_w,
                r.y + 6,
                label,
                11.5,
                15.0,
                if selected { fg } else { muted },
                false,
                if selected {
                    Weight::SEMIBOLD
                } else {
                    Weight::MEDIUM
                },
            );
            self.hits.agent_pills.push((r, id));
            tx += pw + 2;
        }

        // Subtle vertical separator before PR pill
        if tx + 56 <= left_limit {
            canvas.draw_vline(tx + 4, ty + 6, 14, border, 180);
            tx += 12;
            let pr_active = self.pr_picker_open || self.selected_pr.is_some();
            let pr_label = if let Some(num) = self.selected_pr {
                format!("#{num}")
            } else {
                "PR".to_owned()
            };
            let pr_tw = text.measure_text_weight(&pr_label, 11.5, false, Weight::MEDIUM);
            let pr_w = pr_tw + 30;
            if tx + pr_w <= left_limit {
                let pr_r = UiRect::new(tx, ty, pr_w, pill_h);
                if pr_active {
                    canvas.fill_rounded_rect(
                        pr_r.x,
                        pr_r.y,
                        pr_r.w,
                        pr_r.h,
                        13,
                        mix_rgb(surface, accent, 38),
                        255,
                    );
                    canvas.stroke_rounded_rect(
                        pr_r.x,
                        pr_r.y,
                        pr_r.w,
                        pr_r.h,
                        13.0,
                        1.0,
                        mix_rgb(border, accent, 115),
                        255,
                    );
                } else {
                    canvas.fill_rounded_rect(
                        pr_r.x,
                        pr_r.y,
                        pr_r.w,
                        pr_r.h,
                        13,
                        mix_rgb(surface, fg, 6),
                        160,
                    );
                }
                draw_pr_icon(
                    canvas,
                    UiRect::new(pr_r.x + 8, pr_r.y + 6, 14, 14),
                    if pr_active { accent } else { muted },
                );
                text.draw_text_weight(
                    canvas,
                    pr_r.x + 24,
                    pr_r.y + 6,
                    &pr_label,
                    11.5,
                    15.0,
                    if pr_active { accent } else { muted },
                    false,
                    Weight::MEDIUM,
                );
                self.hits.pr_toggle = pr_r;
            }
        }

        // Centered airy floating suggestion pills beneath composer
        let sr = hero.suggestions_row;
        let mut chip_widths = Vec::with_capacity(SUGGESTIONS.len());
        let mut total_w = 0;
        let gap = 8;
        for (label, _, _) in SUGGESTIONS {
            let w = text.measure_text_weight(label, 11.0, false, Weight::MEDIUM) + 28;
            if total_w + w > sr.w && !chip_widths.is_empty() {
                break;
            }
            chip_widths.push(w);
            total_w += w + gap;
        }
        total_w = (total_w - gap).max(0);
        let mut sx = sr.x + ((sr.w - total_w) / 2).max(0);
        for (idx, pw) in chip_widths.into_iter().enumerate() {
            let (label, _, is_diff) = SUGGESTIONS[idx];
            let r = UiRect::new(sx, sr.y + 2, pw, 26);
            let pill_bg = mix_rgb(bg, surface, if dark { 150 } else { 220 });
            let pill_border = mix_rgb(border, bg, if dark { 95 } else { 50 });
            canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 13, pill_bg, 220);
            canvas.stroke_rounded_rect(r.x, r.y, r.w, r.h, 13.0, 1.0, pill_border, 210);
            let dot_col = if is_diff {
                accent
            } else {
                mix_rgb(muted, accent, 90)
            };
            canvas.fill_circle(r.x as f32 + 11.0, r.y as f32 + 13.0, 2.3, dot_col, 220);
            text.draw_text_weight(
                canvas,
                r.x + 19,
                r.y + 6,
                label,
                11.0,
                15.0,
                mix_rgb(muted, fg, 60),
                false,
                Weight::MEDIUM,
            );
            self.hits.presets.push((r, idx));
            sx += pw + gap;
        }

        // Optional floating PR Picker drawer directly below suggestions
        if let Some(picker) = hero.pr_picker {
            self.hits.pr_picker = Some(picker);
            canvas.draw_soft_shadow(
                picker.x,
                picker.y,
                picker.w,
                picker.h,
                12,
                14,
                8,
                0x000000,
                if dark { 92 } else { 28 },
            );
            canvas.fill_linear_gradient_rounded_rect(
                picker.x,
                picker.y,
                picker.w,
                picker.h,
                12,
                false,
                mix_rgb(surface, fg, 8),
                255,
                mix_rgb(bg, surface, 220),
                255,
            );
            canvas.stroke_rounded_rect(
                picker.x,
                picker.y,
                picker.w,
                picker.h,
                12.0,
                1.0,
                mix_rgb(border, accent, 70),
                255,
            );
            canvas.draw_top_specular_edge(
                picker.x,
                picker.y,
                picker.w,
                12,
                0xffffff,
                if dark { 38 } else { 110 },
            );

            // Picker header
            draw_pr_icon(
                canvas,
                UiRect::new(picker.x + 14, picker.y + 11, 14, 14),
                accent,
            );
            let h_w = text.draw_text_weight(
                canvas,
                picker.x + 34,
                picker.y + 10,
                "Pull Requests",
                12.0,
                16.0,
                fg,
                false,
                Weight::SEMIBOLD,
            );
            if !self.can_post_pr_comment {
                draw_badge_pill(
                    canvas,
                    text,
                    picker.x + 42 + h_w,
                    picker.y + 8,
                    19,
                    "Read-only",
                    None,
                    muted,
                    mix_rgb(surface, bg, 80),
                    Some(border),
                    false,
                );
            }
            let close_r = UiRect::new(picker.x + picker.w - 30, picker.y + 7, 22, 22);
            draw_close_x(canvas, close_r, muted);
            self.hits.pr_picker_close = Some(close_r);
            canvas.draw_hline(
                picker.x + 12,
                picker.y + 35,
                picker.w - 24,
                mix_rgb(border, bg, 80),
                255,
            );

            // Picker body
            let content = UiRect::new(
                picker.x + 12,
                picker.y + 44,
                (picker.w - 24).max(40),
                (picker.h - 54).max(20),
            );
            if let Some(err) = &self.pr_error {
                let err_tint = if dark { 0x3b1d24 } else { 0xfee2e2 };
                let err_col = if dark { 0xfca5a5 } else { 0xb91c1c };
                let err_border = if dark { 0x7f1d1d } else { 0xfca5a5 };
                canvas.fill_rounded_rect(
                    content.x,
                    content.y,
                    content.w,
                    content.h.min(78),
                    8,
                    err_tint,
                    210,
                );
                canvas.stroke_rounded_rect(
                    content.x,
                    content.y,
                    content.w,
                    content.h.min(78),
                    8.0,
                    1.0,
                    err_border,
                    180,
                );
                let cleaned = clean_pr_error_text(err);
                text.draw_text_wrapped(
                    canvas,
                    content.x + 12,
                    content.y + 10,
                    (content.w - 24).max(20) as f32,
                    (content.h.min(78) - 20).max(16) as f32,
                    &cleaned,
                    11.0,
                    16.0,
                    err_col,
                    false,
                    Weight::NORMAL,
                );
            } else if self.pr_list.is_empty() {
                text.draw_text(
                    canvas,
                    content.x + 4,
                    content.y + 12,
                    "No open pull requests found for this workspace.",
                    12.0,
                    16.0,
                    muted,
                    false,
                );
            } else {
                let mut ry = content.y;
                for pr in self.pr_list.iter().take(3) {
                    let row = UiRect::new(content.x, ry, content.w, 30);
                    let selected = self.selected_pr == Some(pr.number);
                    if selected {
                        canvas.fill_rounded_rect(
                            row.x,
                            row.y,
                            row.w,
                            row.h,
                            7,
                            mix_rgb(surface, accent, 42),
                            255,
                        );
                    }
                    let dot_col = ci_badge_color(pr.ci_status, accent, fg, muted);
                    canvas.fill_circle(row.x as f32 + 12.0, row.y as f32 + 15.0, 3.3, dot_col, 255);
                    let num_s = format!("#{}", pr.number);
                    let nw = text.draw_text_weight(
                        canvas,
                        row.x + 24,
                        row.y + 7,
                        &num_s,
                        11.5,
                        16.0,
                        if selected { accent } else { muted },
                        true,
                        Weight::MEDIUM,
                    );
                    let ref_s = format!("{} → {}", pr.head_ref, pr.base_ref);
                    let ref_w = text.measure_text(&ref_s, 10.5, true);
                    let show_ref = row.w > nw + ref_w + 180;
                    let title_right = if show_ref {
                        text.draw_text(
                            canvas,
                            row.x + row.w - ref_w - 10,
                            row.y + 8,
                            &ref_s,
                            10.5,
                            14.0,
                            muted,
                            true,
                        );
                        row.x + row.w - ref_w - 20
                    } else {
                        row.x + row.w - 10
                    };
                    let title_x = row.x + 32 + nw;
                    canvas.with_clip(
                        title_x,
                        row.y,
                        (title_right - title_x).max(0),
                        row.h,
                        |cv| {
                            text.draw_text_weight(
                                cv,
                                title_x,
                                row.y + 7,
                                &pr.title,
                                12.0,
                                16.0,
                                fg,
                                false,
                                Weight::MEDIUM,
                            );
                        },
                    );
                    self.hits.pr_rows.push((row, pr.number));
                    ry += 32;
                }
            }
        }

        // Minimal floating footer hint directly on canvas (no heavy status bar box)
        let footer_text = self.notice.clone().unwrap_or_else(|| {
            "Enter to start  ·  Shift+Enter newline  ·  PR to attach a pull request".to_owned()
        });
        let fw = text.measure_text(&footer_text, 11.0, false);
        let fy = body.y + body.h - 28;
        if fw <= body.w - 32 && fy > hero.suggestions_row.y + 30 && !show_picker {
            let fx = body.x + (body.w - fw) / 2;
            let f_col = if self.notice.is_some() {
                accent
            } else {
                mix_rgb(muted, bg, if dark { 95 } else { 50 })
            };
            text.draw_text(canvas, fx, fy, &footer_text, 11.0, 15.0, f_col, false);
        }
    }

    fn render_companion_header(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        top_bar: UiRect,
    ) {
        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let dark = self.theme.dark;

        canvas.fill_linear_gradient_rounded_rect(
            top_bar.x,
            top_bar.y,
            top_bar.w,
            top_bar.h,
            0,
            false,
            mix_rgb(surface, fg, if dark { 6 } else { 2 }),
            255,
            surface,
            255,
        );
        canvas.draw_hline(top_bar.x, top_bar.y + top_bar.h - 1, top_bar.w, border, 255);

        // Leave breathing room on the right for Desktop's floating hover drag handle (`⋮⋮`) and close (`×`) button.
        let mut rx = top_bar.x + top_bar.w - 54;
        let btn_y = top_bar.y + 10;
        let btn_h = 24;

        if top_bar.w >= 580 {
            let setup_r = UiRect::new(rx - 44, btn_y, 44, btn_h);
            draw_button(
                canvas,
                text,
                setup_r,
                "New",
                11.0,
                ButtonVariant::Ghost,
                &self.theme,
            );
            self.hits.setup_toggle = setup_r;
            rx = setup_r.x - 6;
        }

        let open_q = self
            .session
            .as_ref()
            .map(|s| s.questions.iter().filter(|q| !q.resolved).count())
            .unwrap_or(0);
        let q_label = if open_q > 0 {
            format!("Ask {open_q}")
        } else {
            "Ask".to_owned()
        };
        let q_active = self.questions_drawer_open || self.question_composer_open;
        let q_w = text.measure_text_weight(&q_label, 11.0, false, Weight::MEDIUM) + 18;
        let q_r = UiRect::new(rx - q_w, btn_y, q_w, btn_h);
        draw_badge_pill(
            canvas,
            text,
            q_r.x,
            q_r.y,
            q_r.h,
            &q_label,
            None,
            if q_active { accent } else { fg },
            if q_active {
                mix_rgb(surface, accent, 44)
            } else {
                mix_rgb(surface, bg, 50)
            },
            Some(if q_active {
                mix_rgb(border, accent, 120)
            } else {
                border
            }),
            false,
        );
        self.hits.questions_toggle = q_r;
        rx = q_r.x - 6;

        if top_bar.w >= 500 {
            let fwd_r = UiRect::new(rx - 22, btn_y, 22, btn_h);
            let back_r = UiRect::new(fwd_r.x - 24, btn_y, 22, btn_h);
            let can_back = !self.history.is_empty() && self.history_idx > 0;
            let can_fwd = self.history_idx + 1 < self.history.len();
            draw_chevron_left(
                canvas,
                back_r,
                if can_back { fg } else { mix_rgb(muted, bg, 70) },
            );
            draw_chevron_right(
                canvas,
                fwd_r,
                if can_fwd { fg } else { mix_rgb(muted, bg, 70) },
            );
            self.hits.history_back = back_r;
            self.hits.history_fwd = fwd_r;
            rx = back_r.x - 4;
        }

        if top_bar.w >= 560 && rx > 280 {
            let swap_r = UiRect::new(rx - 22, btn_y, 22, btn_h);
            let flip_r = UiRect::new(swap_r.x - 24, btn_y, 22, btn_h);
            draw_split_flip_icon(canvas, flip_r, muted);
            draw_swap_icon(canvas, swap_r, muted);
            self.hits.layout_flip = flip_r;
            self.hits.layout_swap = swap_r;
            rx = flip_r.x - 6;
        }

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
        let follow_w = text.measure_text_weight(follow_label, 11.0, false, Weight::MEDIUM) + 28;
        let follow_r = UiRect::new(rx - follow_w, btn_y, follow_w, btn_h);
        if self.following_agent {
            canvas.fill_circle(
                follow_r.x as f32 + 10.0,
                follow_r.y as f32 + 12.0,
                5.5,
                dot_col,
                44,
            );
        }
        draw_badge_pill(
            canvas,
            text,
            follow_r.x,
            follow_r.y,
            follow_r.h,
            follow_label,
            Some(dot_col),
            if self.following_agent { fg } else { muted },
            if self.following_agent {
                mix_rgb(surface, accent, 34)
            } else {
                mix_rgb(surface, bg, 50)
            },
            Some(if self.following_agent {
                mix_rgb(border, accent, 115)
            } else {
                border
            }),
            false,
        );
        self.hits.follow_toggle = follow_r;
        rx = follow_r.x - 6;

        if self.mode != ReaderMode::Diff && self.viewer.anchor_start.is_some() && rx > 220 {
            let fold_label = if self.focus_context_folded {
                "Full"
            } else {
                "Focus"
            };
            let fold_w = text.measure_text_weight(fold_label, 11.0, false, Weight::MEDIUM) + 16;
            let fold_r = UiRect::new(rx - fold_w, btn_y, fold_w, btn_h);
            draw_badge_pill(
                canvas,
                text,
                fold_r.x,
                fold_r.y,
                fold_r.h,
                fold_label,
                None,
                if self.focus_context_folded {
                    muted
                } else {
                    accent
                },
                mix_rgb(surface, bg, 50),
                Some(border),
                false,
            );
            self.hits.fold_toggle = fold_r;
            rx = fold_r.x - 6;
        }

        let show_diff_btn = self.diff_text.is_some()
            || matches!(
                self.starter_scope,
                StarterScopeKind::GitDiff | StarterScopeKind::PullRequest
            )
            || self.mode == ReaderMode::Diff;
        if show_diff_btn && rx > 180 {
            let diff_label = if self.mode == ReaderMode::Diff {
                "Code"
            } else {
                "Diff"
            };
            let dw = text.measure_text_weight(diff_label, 11.0, false, Weight::MEDIUM) + 16;
            let diff_r = UiRect::new(rx - dw, btn_y, dw, btn_h);
            let active = self.mode == ReaderMode::Diff;
            draw_badge_pill(
                canvas,
                text,
                diff_r.x,
                diff_r.y,
                diff_r.h,
                diff_label,
                None,
                if active { accent } else { fg },
                if active {
                    mix_rgb(surface, accent, 44)
                } else {
                    mix_rgb(surface, bg, 50)
                },
                Some(if active {
                    mix_rgb(border, accent, 120)
                } else {
                    border
                }),
                false,
            );
            self.hits.diff_toggle = diff_r;
            rx = diff_r.x - 6;
        }

        if let Some(session) = &self.session
            && rx > 160
        {
            let done = session.steps.iter().filter(|s| s.completed).count();
            let s_label = format!("{done}/{}", session.steps.len());
            let sw = text.measure_text_weight(&s_label, 11.0, true, Weight::MEDIUM) + 32;
            let s_r = UiRect::new(rx - sw, btn_y, sw, btn_h);
            let active = self.steps_drawer_open;
            canvas.fill_rounded_rect(
                s_r.x,
                s_r.y,
                s_r.w,
                s_r.h,
                10,
                if active {
                    mix_rgb(surface, accent, 48)
                } else {
                    mix_rgb(surface, bg, 50)
                },
                255,
            );
            canvas.stroke_rounded_rect(
                s_r.x,
                s_r.y,
                s_r.w,
                s_r.h,
                10.0,
                1.0,
                if active {
                    mix_rgb(border, accent, 130)
                } else {
                    border
                },
                255,
            );
            text.draw_text_weight(
                canvas,
                s_r.x + 10,
                s_r.y + 5,
                &s_label,
                11.0,
                14.0,
                if active { accent } else { fg },
                true,
                Weight::MEDIUM,
            );
            draw_chevron_down(
                canvas,
                UiRect::new(s_r.x + s_r.w - 20, s_r.y + 5, 14, 14),
                if active { accent } else { muted },
            );
            self.hits.steps_toggle = s_r;
            rx = s_r.x - 8;
        }

        // Left: parent/ (muted) + filename (bright semibold) + soft language pill
        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("No file");
        let syntax_badge = grammars.badge_for_path(path_label);
        let badge_w = text.measure_text_weight(&syntax_badge, 10.5, true, Weight::MEDIUM) + 14;
        let left_avail = (rx - 14).max(0);
        if left_avail > 24 {
            let show_badge = self.viewer.state.is_some() && left_avail > badge_w + 90;
            let path_max_w = if show_badge {
                left_avail - badge_w - 8
            } else {
                left_avail
            };
            let mut tx = 14;
            canvas.with_clip(tx, top_bar.y, path_max_w.max(0), top_bar.h, |c| {
                if let Some(pos) = path_label.rfind('/') {
                    let parent = &path_label[..=pos];
                    let file = &path_label[pos + 1..];
                    tx += text.draw_text(c, tx, top_bar.y + 14, parent, 12.0, 16.0, muted, true);
                    tx += text.draw_text_weight(
                        c,
                        tx,
                        top_bar.y + 14,
                        file,
                        12.0,
                        16.0,
                        fg,
                        true,
                        Weight::SEMIBOLD,
                    );
                } else {
                    tx += text.draw_text_weight(
                        c,
                        tx,
                        top_bar.y + 14,
                        path_label,
                        12.0,
                        16.0,
                        fg,
                        true,
                        Weight::SEMIBOLD,
                    );
                }
            });
            if show_badge {
                let bx = (tx + 8).min(rx - badge_w);
                draw_badge_pill(
                    canvas,
                    text,
                    bx,
                    top_bar.y + 12,
                    20,
                    &syntax_badge,
                    None,
                    accent,
                    mix_rgb(surface, accent, 32),
                    None,
                    true,
                );
            }
        }
    }

    fn render_spotlight_banner(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        banner: UiRect,
        spot: &CodeSpotlight,
    ) {
        let fg = self.theme.foreground_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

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
            3.2,
            accent,
            255,
        );
        let msg = format!(
            "Agent spotlight: {}:{}",
            spot.target.relative_path, spot.target.start_line
        );
        let btn = UiRect::new(banner.x + banner.w - 76, banner.y + 4, 64, 22);
        canvas.with_clip(
            banner.x + 26,
            banner.y,
            (btn.x - (banner.x + 34)).max(0),
            banner.h,
            |c| {
                text.draw_text_weight(
                    c,
                    banner.x + 26,
                    banner.y + 7,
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
            canvas,
            text,
            btn,
            "Follow",
            11.0,
            ButtonVariant::Primary,
            &self.theme,
        );
        self.hits.banner_follow = Some(btn);
    }

    fn render_fold_bar(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        rect: UiRect,
        hidden_count: usize,
        is_above: bool,
    ) {
        let surface = self.theme.surface_rgb;
        let bg = self.theme.background_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let bar_bg = mix_rgb(bg, surface, 120);
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bar_bg, 255);
        if is_above {
            canvas.draw_hline(rect.x, rect.y + rect.h - 1, rect.w, border, 220);
        } else {
            canvas.draw_hline(rect.x, rect.y, rect.w, border, 220);
        }

        let icon_r = UiRect::new(rect.x + 12, rect.y + 8, 14, 14);
        if is_above {
            draw_chevron_up(canvas, icon_r, mix_rgb(muted, accent, 80));
        } else {
            draw_chevron_down(canvas, icon_r, mix_rgb(muted, accent, 80));
        }

        let dir = if is_above { "above" } else { "below" };
        let label = format!("{hidden_count} lines {dir}");
        let all_btn = UiRect::new(rect.x + rect.w - 46, rect.y + 5, 36, 20);
        let plus_btn = UiRect::new(all_btn.x - 46, rect.y + 5, 40, 20);

        canvas.with_clip(
            rect.x + 32,
            rect.y,
            (plus_btn.x - (rect.x + 40)).max(0),
            rect.h,
            |c| {
                text.draw_text(c, rect.x + 32, rect.y + 7, &label, 11.0, 16.0, muted, true);
            },
        );
        canvas.fill_rounded_rect(
            plus_btn.x,
            plus_btn.y,
            plus_btn.w,
            plus_btn.h,
            6,
            mix_rgb(surface, accent, 30),
            255,
        );
        canvas.stroke_rounded_rect(
            plus_btn.x,
            plus_btn.y,
            plus_btn.w,
            plus_btn.h,
            6.0,
            1.0,
            mix_rgb(border, accent, 90),
            255,
        );
        let pw = text.measure_text_weight("+20", 10.5, true, Weight::MEDIUM);
        text.draw_text_weight(
            canvas,
            plus_btn.x + (plus_btn.w - pw) / 2,
            plus_btn.y + 3,
            "+20",
            10.5,
            14.0,
            accent,
            true,
            Weight::MEDIUM,
        );

        canvas.fill_rounded_rect(all_btn.x, all_btn.y, all_btn.w, all_btn.h, 6, surface, 255);
        canvas.stroke_rounded_rect(
            all_btn.x, all_btn.y, all_btn.w, all_btn.h, 6.0, 1.0, border, 255,
        );
        let aw = text.measure_text_weight("All", 10.5, true, Weight::MEDIUM);
        text.draw_text_weight(
            canvas,
            all_btn.x + (all_btn.w - aw) / 2,
            all_btn.y + 3,
            "All",
            10.5,
            14.0,
            muted,
            true,
            Weight::MEDIUM,
        );

        if is_above {
            self.hits.fold_above_bar = Some(rect);
            self.hits.fold_above_plus = Some(plus_btn);
            self.hits.fold_above_all = Some(all_btn);
        } else {
            self.hits.fold_below_bar = Some(rect);
            self.hits.fold_below_plus = Some(plus_btn);
            self.hits.fold_below_all = Some(all_btn);
        }
    }

    fn render_code_companion(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        area: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let bg = self.theme.background_rgb;
        let dark = self.theme.dark;

        self.viewer.ensure_highlights(grammars);
        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.clone())
            .unwrap_or_default();

        let ViewerContent::Text { lines, .. } = &self.viewer.content else {
            let card_w = (area.w - 40).clamp(160, 420);
            let card_h = 108;
            let card_x = area.x + ((area.w - card_w) / 2).max(16);
            let card_y = area.y + ((area.h - card_h) / 2).max(16);
            canvas.draw_soft_shadow(
                card_x,
                card_y,
                card_w,
                card_h,
                12,
                12,
                6,
                0x000000,
                if dark { 64 } else { 20 },
            );
            canvas.fill_linear_gradient_rounded_rect(
                card_x,
                card_y,
                card_w,
                card_h,
                12,
                false,
                mix_rgb(surface, fg, 6),
                255,
                surface,
                255,
            );
            canvas.stroke_rounded_rect(card_x, card_y, card_w, card_h, 12.0, 1.0, border, 255);
            canvas.draw_top_specular_edge(
                card_x,
                card_y,
                card_w,
                12,
                0xffffff,
                if dark { 32 } else { 90 },
            );
            text.draw_text_weight(
                canvas,
                card_x + 20,
                card_y + 22,
                "Waiting for agent",
                14.5,
                20.0,
                fg,
                false,
                Weight::SEMIBOLD,
            );
            text.draw_text_wrapped(
                canvas,
                card_x + 20,
                card_y + 48,
                (card_w - 40) as f32,
                40.0,
                "Focused code appears here automatically when your AI CLI calls focus-code.",
                12.0,
                17.0,
                muted,
                false,
                Weight::NORMAL,
            );
            return;
        };

        let digits = lines.len().max(1).to_string().len().max(3);
        let gutter_w = (digits as i32 * 8 + 18).clamp(44, 72);
        let code_x = area.x + gutter_w + 12;
        let code_w = (area.w - gutter_w - 20).max(0);

        if let Some((vis_start, vis_end, focus_s, focus_e)) = self.folded_window(lines.len()) {
            let lines_snapshot = lines.clone();
            let has_above = vis_start > 0;
            let has_below = vis_end < lines_snapshot.len();
            let top_bar_h = if has_above { FOLD_BAR_H } else { 0 };
            let bot_bar_h = if has_below { FOLD_BAR_H } else { 0 };
            let mut cy = area.y;

            if has_above {
                self.render_fold_bar(
                    canvas,
                    text,
                    UiRect::new(area.x, cy, area.w, FOLD_BAR_H),
                    vis_start,
                    true,
                );
                cy += FOLD_BAR_H;
            }

            let avail_code_h = (area.h - top_bar_h - bot_bar_h - 4).max(CODE_LINE_H);
            let max_visible_rows = (avail_code_h / CODE_LINE_H).max(1) as usize;
            let window_len = vis_end - vis_start;
            let max_scroll = window_len.saturating_sub(max_visible_rows);
            if self.folded_scroll > max_scroll {
                self.folded_scroll = max_scroll;
            }
            let draw_start = vis_start + self.folded_scroll;
            let draw_end = (draw_start + max_visible_rows).min(vis_end);

            cy += 4;
            for (idx, line_text) in lines_snapshot
                .iter()
                .enumerate()
                .take(draw_end)
                .skip(draw_start)
            {
                let line_no = (idx + 1) as u32;
                let focused = idx >= focus_s && idx <= focus_e;
                if focused {
                    canvas.fill_linear_gradient_rounded_rect(
                        area.x,
                        cy,
                        area.w,
                        CODE_LINE_H,
                        0,
                        true,
                        mix_rgb(bg, accent, if dark { 48 } else { 32 }),
                        255,
                        mix_rgb(bg, accent, if dark { 14 } else { 10 }),
                        255,
                    );
                    canvas.fill_rounded_rect(area.x, cy, 3, CODE_LINE_H, 1, accent, 255);
                }
                let num_str = line_no.to_string();
                let nw = text.measure_text(&num_str, 12.0, true);
                text.draw_text(
                    canvas,
                    (area.x + gutter_w - nw - 6).max(area.x + 4),
                    cy + 2,
                    &num_str,
                    12.0,
                    18.0,
                    if focused { accent } else { muted },
                    true,
                );
                let dim = !focused && self.dim_surrounding;
                let fallback;
                let spans = match self.viewer.cached_line_spans(idx) {
                    Some(cached) => cached,
                    None => {
                        fallback = grammars.highlight_line(&path_label, line_text);
                        &fallback
                    }
                };
                canvas.with_clip(code_x, cy, code_w, CODE_LINE_H, |c| {
                    let mut lx = code_x;
                    for span in spans {
                        if let Some(seg) = line_text.get(span.start..span.end) {
                            let base_col = token_color(span.kind, fg, muted, accent, dark);
                            let col = if dim {
                                mix_rgb(base_col, bg, 86)
                            } else {
                                base_col
                            };
                            lx += text.draw_text(c, lx, cy + 2, seg, 12.5, 18.0, col, true);
                        }
                    }
                });
                cy += CODE_LINE_H;
            }

            if has_below {
                self.render_fold_bar(
                    canvas,
                    text,
                    UiRect::new(
                        area.x,
                        cy.min(area.y + area.h - FOLD_BAR_H),
                        area.w,
                        FOLD_BAR_H,
                    ),
                    lines_snapshot.len() - vis_end,
                    false,
                );
            }
            if window_len > max_visible_rows {
                draw_scrollbar(
                    canvas,
                    area.x + area.w - 2,
                    area.y + top_bar_h + 4,
                    avail_code_h,
                    window_len,
                    max_visible_rows,
                    self.folded_scroll,
                    muted,
                );
            }
            return;
        }

        // Unfolded full-file view (100% pane width)
        let visible = ((area.h - 8).max(CODE_LINE_H) / CODE_LINE_H) as usize;
        let anchor_s = self.viewer.anchor_start;
        let anchor_e = self.viewer.anchor_end.or(anchor_s);
        let mut cy = area.y + 6;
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
                canvas.fill_linear_gradient_rounded_rect(
                    area.x,
                    cy,
                    area.w,
                    CODE_LINE_H,
                    0,
                    true,
                    mix_rgb(bg, accent, if dark { 48 } else { 32 }),
                    255,
                    mix_rgb(bg, accent, if dark { 14 } else { 10 }),
                    255,
                );
                canvas.fill_rounded_rect(area.x, cy, 3, CODE_LINE_H, 1, accent, 255);
            }
            let num_str = line_no.to_string();
            let nw = text.measure_text(&num_str, 12.0, true);
            text.draw_text(
                canvas,
                (area.x + gutter_w - nw - 6).max(area.x + 4),
                cy + 2,
                &num_str,
                12.0,
                18.0,
                if focused { accent } else { muted },
                true,
            );
            let dim = !focused && self.dim_surrounding && anchor_s.is_some();
            let fallback;
            let spans = match self.viewer.cached_line_spans(idx) {
                Some(cached) => cached,
                None => {
                    fallback = grammars.highlight_line(&path_label, &lines[idx]);
                    &fallback
                }
            };
            canvas.with_clip(code_x, cy, code_w, CODE_LINE_H, |c| {
                let mut lx = code_x;
                for span in spans {
                    if let Some(seg) = lines[idx].get(span.start..span.end) {
                        let base_col = token_color(span.kind, fg, muted, accent, dark);
                        let col = if dim {
                            mix_rgb(base_col, bg, 118)
                        } else {
                            base_col
                        };
                        lx += text.draw_text(c, lx, cy + 2, seg, 12.5, 18.0, col, true);
                    }
                }
            });
            cy += CODE_LINE_H;
        }
        draw_scrollbar(
            canvas,
            area.x + area.w - 2,
            area.y + 4,
            (area.h - 8).max(0),
            lines.len(),
            visible,
            self.viewer.scroll_line,
            muted,
        );
    }

    fn render_steps_popover(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        shell: ReaderShellLayout,
    ) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let bg = self.theme.background_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let dark = self.theme.dark;

        let pop_w = (shell.code_area.w - 24).clamp(180, 340);
        let pop_h = (shell.code_area.h - 20).clamp(120, 360);
        let pop_x = shell.code_area.x + shell.code_area.w - pop_w - 12;
        let pop_y = shell.code_area.y + 8;
        let pop = UiRect::new(pop_x, pop_y, pop_w, pop_h);
        self.hits.steps_popover = Some(pop);

        canvas.draw_soft_shadow(
            pop.x,
            pop.y,
            pop.w,
            pop.h,
            12,
            16,
            8,
            0x000000,
            if dark { 110 } else { 32 },
        );
        canvas.fill_linear_gradient_rounded_rect(
            pop.x,
            pop.y,
            pop.w,
            pop.h,
            12,
            false,
            mix_rgb(surface, fg, if dark { 8 } else { 2 }),
            255,
            mix_rgb(bg, surface, 225),
            255,
        );
        canvas.stroke_rounded_rect(
            pop.x,
            pop.y,
            pop.w,
            pop.h,
            12.0,
            1.0,
            mix_rgb(border, accent, 80),
            255,
        );
        canvas.draw_top_specular_edge(
            pop.x,
            pop.y,
            pop.w,
            12,
            0xffffff,
            if dark { 38 } else { 110 },
        );

        let mut y = pop.y + 12;
        let done = session.steps.iter().filter(|s| s.completed).count();
        let count_label = format!("{done}/{}", session.steps.len());
        let badge_w = text.measure_text_weight(&count_label, 11.0, true, Weight::MEDIUM) + 16;
        draw_badge_pill(
            canvas,
            text,
            pop.x + pop.w - badge_w - 12,
            y - 1,
            20,
            &count_label,
            None,
            accent,
            mix_rgb(surface, accent, 38),
            None,
            true,
        );
        canvas.with_clip(pop.x + 14, y, (pop.w - badge_w - 32).max(0), 20, |c| {
            text.draw_text_weight(
                c,
                pop.x + 14,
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
            if y + 32 > pop.y + pop.h - 48 {
                break;
            }
            let is_active = self.active_step_id.as_deref() == Some(step.id.as_str());
            let r = UiRect::new(pop.x + 8, y, pop.w - 16, 28);
            if is_active {
                canvas.fill_rounded_rect(r.x, r.y, r.w, r.h, 6, mix_rgb(surface, accent, 42), 255);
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

        let active_step: Option<&WalkthroughStep> = session
            .steps
            .iter()
            .find(|s| self.active_step_id.as_deref() == Some(s.id.as_str()))
            .or_else(|| session.steps.first());
        if let Some(step) = active_step {
            y += 6;
            canvas.draw_hline(pop.x + 12, y, pop.w - 24, border, 255);
            y += 10;
            let parsed = parse_safe_markdown(&step.markdown);
            let max_w = (pop.w - 28).max(40) as f32;
            for block in parsed.blocks.iter().take(6) {
                let rem = (pop.y + pop.h - y - 34).max(0);
                if rem < 16 {
                    break;
                }
                match block {
                    MarkdownBlock::Heading(s) => {
                        y += text.draw_text_wrapped(
                            canvas,
                            pop.x + 14,
                            y,
                            max_w,
                            rem as f32,
                            s,
                            11.5,
                            16.0,
                            accent,
                            false,
                            Weight::SEMIBOLD,
                        ) + 4;
                    }
                    MarkdownBlock::Paragraph(s) => {
                        y += text.draw_text_wrapped(
                            canvas,
                            pop.x + 14,
                            y,
                            max_w,
                            rem as f32,
                            s,
                            11.5,
                            16.0,
                            fg,
                            false,
                            Weight::NORMAL,
                        ) + 5;
                    }
                    MarkdownBlock::Bullet(s) => {
                        canvas.fill_circle(pop.x as f32 + 18.0, y as f32 + 8.0, 2.0, accent, 255);
                        y += text.draw_text_wrapped(
                            canvas,
                            pop.x + 26,
                            y,
                            (max_w - 12.0).max(20.0),
                            rem as f32,
                            s,
                            11.5,
                            16.0,
                            fg,
                            false,
                            Weight::NORMAL,
                        ) + 4;
                    }
                    MarkdownBlock::CodeBlock(lines) => {
                        let snippet = lines.join("\n");
                        let est_h = ((lines.len().min(3) as i32) * 15 + 10).min(rem);
                        canvas.fill_rounded_rect(
                            pop.x + 12,
                            y,
                            pop.w - 24,
                            est_h,
                            5,
                            mix_rgb(bg, surface, 80),
                            255,
                        );
                        text.draw_text_wrapped(
                            canvas,
                            pop.x + 18,
                            y + 5,
                            (pop.w - 36).max(20) as f32,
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
            let mut cx = pop.x + 14;
            for chip in parsed.jump_chips.iter().take(4) {
                if y + 24 > pop.y + pop.h {
                    break;
                }
                let est_w = text.measure_text_weight(&chip.label, 11.0, true, Weight::MEDIUM) + 18;
                if cx + est_w > pop.x + pop.w - 12 && cx > pop.x + 14 {
                    break;
                }
                let pw = draw_badge_pill(
                    canvas,
                    text,
                    cx,
                    y,
                    22,
                    &chip.label,
                    None,
                    accent,
                    mix_rgb(surface, accent, 38),
                    Some(mix_rgb(border, accent, 100)),
                    true,
                );
                self.hits.jump_chips.push((
                    UiRect::new(cx, y, pw, 22),
                    chip.path.clone(),
                    chip.start_line,
                    chip.end_line,
                ));
                cx += pw + 6;
            }
        }
    }

    fn render_diff(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        area: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let mut dy = area.y;
        if let Some(num) = self.selected_pr
            && self.starter_scope == StarterScopeKind::PullRequest
        {
            let strip_h = 34;
            canvas.fill_rect(area.x, dy, area.w, strip_h, surface, 255);
            canvas.draw_hline(area.x, dy + strip_h - 1, area.w, border, 255);
            let mut cx = area.x + 12;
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
                if cx + est_w > area.x + area.w - 12 {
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
        let rem_h = (area.y + area.h - dy).max(0);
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
                    canvas.fill_rect(area.x, ly, area.w, 20, bg_col, 255);
                }
                let prefix = format!("{:>4}  ", idx + 1);
                canvas.with_clip(area.x + 10, ly, (area.w - 24).max(0), 20, |c| {
                    let nw =
                        text.draw_text(c, area.x + 10, ly + 1, &prefix, 12.0, 18.0, muted, true);
                    let spans = grammars.highlight_line(path_label, line);
                    let mut lx = area.x + 10 + nw;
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
                area.x + area.w - 2,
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
                area.x + 24,
                dy + 20,
                "No diff loaded.",
                12.5,
                18.0,
                muted,
                false,
            );
        }
    }

    fn render_questions_drawer(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        drawer: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let bg = self.theme.background_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let dark = self.theme.dark;

        canvas.fill_linear_gradient_rounded_rect(
            drawer.x,
            drawer.y,
            drawer.w,
            drawer.h,
            0,
            false,
            mix_rgb(surface, fg, if dark { 6 } else { 2 }),
            255,
            surface,
            255,
        );
        canvas.draw_hline(
            drawer.x,
            drawer.y,
            drawer.w,
            mix_rgb(border, accent, 80),
            255,
        );
        canvas.draw_top_specular_edge(
            drawer.x,
            drawer.y,
            drawer.w,
            8,
            0xffffff,
            if dark { 28 } else { 80 },
        );

        let mut y = drawer.y + 10;
        let list_bottom = drawer.y + drawer.h - 50;
        if let Some(session) = &self.session {
            if session.questions.is_empty() {
                text.draw_text_wrapped(
                    canvas,
                    drawer.x + 14,
                    y + 4,
                    (drawer.w - 28).max(40) as f32,
                    (list_bottom - y).max(16) as f32,
                    "No pinned questions yet. Type below to ask about the focused lines.",
                    11.5,
                    16.0,
                    muted,
                    false,
                    Weight::NORMAL,
                );
            } else {
                for pin in session.questions.iter().rev().take(3) {
                    if y + 36 > list_bottom {
                        break;
                    }
                    let dot_col = if pin.resolved { 0x4ade80 } else { accent };
                    let loc = format!("{}:{}", pin.relative_path, pin.start_line);
                    let lw = draw_badge_pill(
                        canvas,
                        text,
                        drawer.x + 12,
                        y,
                        18,
                        &loc,
                        Some(dot_col),
                        fg,
                        mix_rgb(surface, dot_col, 26),
                        None,
                        true,
                    );
                    canvas.with_clip(
                        drawer.x + 18 + lw,
                        y,
                        (drawer.w - lw - 30).max(0),
                        20,
                        |c| {
                            text.draw_text(
                                c,
                                drawer.x + 18 + lw,
                                y + 1,
                                &pin.question,
                                11.5,
                                16.0,
                                fg,
                                false,
                            );
                        },
                    );
                    y += 24;
                    if let Some(ans) = &pin.answer
                        && y + 18 <= list_bottom
                    {
                        canvas.fill_rounded_rect(drawer.x + 16, y + 2, 2, 14, 1, accent, 255);
                        canvas.with_clip(drawer.x + 24, y, (drawer.w - 36).max(0), 18, |c| {
                            text.draw_text(c, drawer.x + 24, y, ans, 11.0, 15.0, muted, false);
                        });
                        y += 20;
                    }
                }
            }
        } else {
            text.draw_text(
                canvas,
                drawer.x + 14,
                y + 4,
                "Questions attach to an active reading session.",
                11.5,
                16.0,
                muted,
                false,
            );
        }

        // Composer input bar at the bottom of the drawer
        let submit = UiRect::new(drawer.x + drawer.w - 72, drawer.y + drawer.h - 40, 60, 30);
        let field = UiRect::new(
            drawer.x + 12,
            drawer.y + drawer.h - 41,
            (submit.x - drawer.x - 20).max(60),
            32,
        );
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
        self.hits.question_input = Some(field);
        self.hits.submit_question = submit;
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

fn is_meaningful_session_title(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "claude"
            | "claude code"
            | "codex"
            | "agy"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "shell"
            | "pane 1"
            | "code reader"
    )
}

fn sanitize_tab_title(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    *ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_code_guide::protocol::CodePointer;

    fn test_theme() -> PaneThemePalette {
        PaneThemePalette {
            background_rgb: 0x18181b,
            surface_rgb: 0x222228,
            foreground_rgb: 0xe4e4e7,
            muted_rgb: 0x9ca3af,
            accent_rgb: 0x60a5fa,
            border_rgb: 0x3f3f46,
            dark: true,
        }
    }

    #[test]
    fn follow_detour_history_and_question_ime_rect_behave_correctly() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 800, 500, 1.0);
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
        assert!(model.questions_drawer_open);
        assert!(model.ime_cursor_rect().is_some());

        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "escape".into(),
                text: None,
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(!model.question_composer_open);
        assert!(!model.questions_drawer_open);
    }

    #[test]
    fn focus_context_folds_expands_toggles_and_resets_on_new_pointer() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 640, 600, 1.0);
        model.mode = ReaderMode::Walkthrough;
        model.open_pointer("src/main.rs", 25, 28, Some("s1".into()), None);
        model.viewer.content = ViewerContent::Text {
            lines: (1..=60).map(|i| format!("let x{i} = {i};")).collect(),
            loaded_bytes: 600,
            total_bytes: 600,
            truncated: false,
        };

        assert_eq!(model.folded_window(60), Some((21, 31, 24, 27)));

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 640 * 600 * 4];
        model.render(&mut buf, 640 * 4, &mut text, &grammars);

        let plus_above = model.hits.fold_above_plus.expect("fold above +20 pill");
        model.handle_click(plus_above.x as f32 + 2.0, plus_above.y as f32 + 2.0, None);
        assert_eq!(
            model.context_before,
            DEFAULT_CONTEXT_LINES + EXPAND_STEP_LINES
        );
        assert_eq!(model.folded_window(60), Some((1, 31, 24, 27)));

        let plus_below = model.hits.fold_below_plus.expect("fold below +20 pill");
        model.handle_click(plus_below.x as f32 + 2.0, plus_below.y as f32 + 2.0, None);
        assert_eq!(
            model.context_after,
            DEFAULT_CONTEXT_LINES + EXPAND_STEP_LINES
        );
        assert_eq!(model.folded_window(60), Some((1, 51, 24, 27)));

        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "e".into(),
                text: Some("e".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(!model.focus_context_folded);
        assert_eq!(model.folded_window(60), None);
        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "e".into(),
                text: Some("e".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(model.focus_context_folded);

        model.open_pointer("src/main.rs", 10, 12, Some("s2".into()), None);
        assert_eq!(model.context_before, DEFAULT_CONTEXT_LINES);
        assert_eq!(model.context_after, DEFAULT_CONTEXT_LINES);
    }

    #[test]
    fn pr_attachment_suggestion_diff_and_agent_selection_work() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 900, 680, 1.0);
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

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 900 * 680 * 4];
        model.render(&mut buf, 900 * 4, &mut text, &grammars);

        // Select Codex agent pill
        let codex = model
            .hits
            .agent_pills
            .iter()
            .find(|(_, id)| id == "codex")
            .map(|(r, _)| *r)
            .expect("codex pill");
        model.handle_click(codex.x as f32 + 4.0, codex.y as f32 + 4.0, None);
        assert_eq!(model.starter_provider, "codex");

        // Click "Review git diff" suggestion chip -> sets GitDiff scope
        let diff_chip = model.hits.presets[1].0;
        model.handle_click(diff_chip.x as f32 + 4.0, diff_chip.y as f32 + 4.0, None);
        assert_eq!(model.starter_scope, StarterScopeKind::GitDiff);

        // Click PR pill to open drawer
        let pr_btn = model.hits.pr_toggle;
        assert!(matches!(
            model.handle_click(pr_btn.x as f32 + 4.0, pr_btn.y as f32 + 4.0, None),
            ReaderAction::LoadPrList
        ));
        assert!(model.pr_picker_open);

        // Render drawer & click PR row -> attaches chip & closes drawer
        model.render(&mut buf, 900 * 4, &mut text, &grammars);
        let row = model.hits.pr_rows[0].0;
        model.handle_click(row.x as f32 + 4.0, row.y as f32 + 4.0, None);
        assert!(!model.pr_picker_open);
        assert_eq!(model.selected_pr, Some(1085));
        assert_eq!(model.starter_scope, StarterScopeKind::PullRequest);
        assert_eq!(model.status_summary(), "Code Reader · Starter (PR #1085)");

        // Render with attached PR chip & click close × -> detaches back to Topic
        model.render(&mut buf, 900 * 4, &mut text, &grammars);
        let detach = model.hits.pr_chip_detach.expect("pr chip detach button");
        model.handle_click(detach.x as f32 + 4.0, detach.y as f32 + 4.0, None);
        assert_eq!(model.selected_pr, None);
        assert_eq!(model.starter_scope, StarterScopeKind::Topic);
        assert_eq!(model.status_summary(), "Code Reader · Starter");
    }

    #[test]
    fn pr_picker_builds_pr_scope_and_renders_starter_and_diff_badges() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 800, 500, 1.0);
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

    #[test]
    fn choose_launch_target_selects_horizontal_for_wide_and_vertical_after_for_narrow() {
        assert_eq!(
            CodeReaderModel::choose_launch_target(1280, 800, 1.0),
            PaneLaunchTarget::SplitHorizontalBefore
        );
        assert_eq!(
            CodeReaderModel::choose_launch_target(2560, 1600, 2.0),
            PaneLaunchTarget::SplitHorizontalBefore
        );
        // Narrow half-screen or portrait monitor -> A안: Code top, AI CLI bottom.
        assert_eq!(
            CodeReaderModel::choose_launch_target(720, 900, 1.0),
            PaneLaunchTarget::SplitVertical
        );
        assert_eq!(
            CodeReaderModel::choose_launch_target(1000, 950, 1.0),
            PaneLaunchTarget::SplitVertical
        );
    }

    #[test]
    fn compute_tab_auto_title_covers_pr_ai_session_walkthrough_prompt_and_agent_fallbacks() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 1280, 800, 1.0);
        // Before launch in Starter mode -> None.
        assert_eq!(model.compute_tab_auto_title(), None);

        // Launched with no title, no prompt -> agent display name fallback.
        model.session_launched = true;
        assert_eq!(
            model.compute_tab_auto_title().as_deref(),
            Some("Read: Claude Code")
        );

        // Prompt snippet overrides agent name.
        model.starter_instruction = "Trace resume token validation flow\nSecond line".into();
        assert_eq!(
            model.compute_tab_auto_title().as_deref(),
            Some("Read: Trace resume token validation flow")
        );

        // Walkthrough title overrides prompt snippet.
        model.session = Some(ReadingSession {
            session_id: Uuid::new_v4(),
            workspace_id: ws,
            title: "SessionStore Tour".into(),
            scope: ReadingScope::Topic {
                query: "session".into(),
            },
            summary: None,
            steps: Vec::new(),
            questions: Vec::new(),
            spotlight: None,
            updated_unix_ms: 0,
        });
        assert_eq!(
            model.compute_tab_auto_title().as_deref(),
            Some("Read: SessionStore Tour")
        );

        // Generic AI CLI title is ignored; meaningful AI session title wins over walkthrough.
        model.paired_agent_title = Some("claude".into());
        assert_eq!(
            model.compute_tab_auto_title().as_deref(),
            Some("Read: SessionStore Tour")
        );
        model.paired_agent_title = Some("Auth refactor session".into());
        assert_eq!(
            model.compute_tab_auto_title().as_deref(),
            Some("Read: Auth refactor session")
        );

        // PR mode wins and includes short description truncated safely on char boundary.
        model.selected_pr = Some(1094);
        model.pr_list = vec![PullRequestSummary {
            number: 1094,
            title: "Guided Code Reader with Hero Composer and layout polish".into(),
            author: "octocat".into(),
            head_ref: "feature/guided-code-reader".into(),
            base_ref: "main".into(),
            state: "OPEN".into(),
            is_draft: false,
            ci_status: CiRollupStatus::Pass,
        }];
        let pr_title = model.compute_tab_auto_title().expect("PR title");
        assert!(pr_title.starts_with("Read: PR #1094 · "));
        assert!(pr_title.chars().count() <= 42);
    }

    #[test]
    fn companion_header_layout_flip_and_swap_buttons_trigger_actions() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 900, 600, 1.0);
        model.mode = ReaderMode::Walkthrough;
        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 900 * 600 * 4];
        model.render(&mut buf, 900 * 4, &mut text, &grammars);

        let flip = model.hits.layout_flip;
        let swap = model.hits.layout_swap;
        assert!(flip.w > 0 && flip.h > 0);
        assert!(swap.w > 0 && swap.h > 0);
        assert!(matches!(
            model.handle_click(flip.x as f32 + 4.0, flip.y as f32 + 4.0, None),
            ReaderAction::FlipSplitAxis
        ));
        assert!(matches!(
            model.handle_click(swap.x as f32 + 4.0, swap.y as f32 + 4.0, None),
            ReaderAction::SwapPanes
        ));
    }
}
