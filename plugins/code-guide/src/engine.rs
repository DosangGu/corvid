use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::protocol::{
    ANCHOR_SNAP_WINDOW_LINES, AddUserQuestionPayload, CodeCallout, CodePointer, CodeSpotlight,
    CreateWalkthroughPayload, FocusCodePayload, MAX_ANNOTATIONS_PER_STEP,
    MAX_MARKDOWN_BYTES_PER_STEP, MAX_QUESTIONS_PER_SESSION, MAX_SESSION_JSON_BYTES, MAX_SESSIONS,
    MAX_STEPS_PER_SESSION, ReadingRequest, ReadingScope, ReadingSession,
    ResolveUserQuestionPayload, SetReadingRequestPayload, SetStepCompletedPayload,
    UpsertStepPayload, UserQuestionPin, UserReadingContext, WalkthroughStep,
};

pub trait WorkspaceFileReader {
    fn read_file(&self, workspace_id: Uuid, relative_path: &str) -> Result<Vec<u8>, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineError {
    InvalidArgument(String),
    NotFound(String),
    ResourceExhausted(String),
}

impl EngineError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "InvalidArgument",
            Self::NotFound(_) => "NotFound",
            Self::ResourceExhausted(_) => "ResourceExhausted",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::InvalidArgument(msg) | Self::NotFound(msg) | Self::ResourceExhausted(msg) => msg,
        }
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Verifies `(start_line, end_line)` against real file content and snaps `anchor_text`
/// within `±ANCHOR_SNAP_WINDOW_LINES` to eliminate LLM line-number drift.
/// Returns `(snapped_start, snapped_end, drifted, snap_delta)`.
pub fn snap_line_anchor(
    content: &str,
    start_line: u32,
    end_line: u32,
    anchor_text: Option<&str>,
) -> (u32, u32, bool, i32) {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return (1, 1, anchor_text.is_some_and(|a| !a.trim().is_empty()), 0);
    }
    let total = lines.len() as u32;
    let clamped_start = start_line.clamp(1, total);
    let clamped_end = end_line.max(clamped_start).clamp(clamped_start, total);
    let span = clamped_end - clamped_start;

    let Some(needle) = anchor_text.map(str::trim).filter(|s| !s.is_empty()) else {
        return (clamped_start, clamped_end, false, 0);
    };

    let target_idx = (clamped_start - 1) as usize;
    if lines[target_idx].trim().contains(needle) {
        return (clamped_start, clamped_end, false, 0);
    }

    let window = ANCHOR_SNAP_WINDOW_LINES as i32;
    let mut best_delta: Option<i32> = None;
    for dist in 1..=window {
        for sign in [-1_i32, 1_i32] {
            let candidate = target_idx as i32 + sign * dist;
            if candidate < 0 || candidate >= lines.len() as i32 {
                continue;
            }
            if lines[candidate as usize].trim().contains(needle) {
                best_delta = Some(sign * dist);
                break;
            }
        }
        if best_delta.is_some() {
            break;
        }
    }

    match best_delta {
        Some(delta) => {
            let snapped_start = ((clamped_start as i32 + delta).clamp(1, total as i32)) as u32;
            let snapped_end = snapped_start.saturating_add(span).min(total);
            (snapped_start, snapped_end, false, delta)
        }
        None => (clamped_start, clamped_end, true, 0),
    }
}

#[derive(Default)]
pub struct CodeGuideEngine {
    requests: BTreeMap<Uuid, ReadingRequest>,
    contexts: BTreeMap<Uuid, UserReadingContext>,
    sessions: BTreeMap<Uuid, ReadingSession>,
    quick_sessions: BTreeMap<Uuid, Uuid>,
    session_order: VecDeque<Uuid>,
    file_digests: BTreeMap<(Uuid, Uuid, String), String>,
}

pub struct FocusCodeOutcome {
    pub spotlight: CodeSpotlight,
    pub updated_session: Option<ReadingSession>,
}

impl CodeGuideEngine {
    pub fn set_reading_request(
        &mut self,
        payload: SetReadingRequestPayload,
    ) -> Result<ReadingRequest, EngineError> {
        if payload.instruction.trim().is_empty() || payload.instruction.len() > 8 * 1024 {
            return Err(EngineError::InvalidArgument(
                "instruction must be between 1 and 8192 bytes".into(),
            ));
        }
        let req = ReadingRequest {
            workspace_id: payload.workspace_id,
            scope: payload.scope,
            instruction: payload.instruction,
            provider_id: payload.provider_id,
            agent_pane_id: payload.agent_pane_id,
            updated_unix_ms: now_unix_ms(),
        };
        self.requests.insert(payload.workspace_id, req.clone());
        Ok(req)
    }

    pub fn get_reading_request(&self, workspace_id: Uuid) -> Option<ReadingRequest> {
        self.requests.get(&workspace_id).cloned()
    }

    pub fn create_walkthrough(
        &mut self,
        payload: CreateWalkthroughPayload,
        reader: &dyn WorkspaceFileReader,
    ) -> Result<ReadingSession, EngineError> {
        if payload.title.trim().is_empty() || payload.title.len() > 160 {
            return Err(EngineError::InvalidArgument(
                "walkthrough title must be between 1 and 160 bytes".into(),
            ));
        }
        if payload.steps.len() > MAX_STEPS_PER_SESSION {
            return Err(EngineError::ResourceExhausted(format!(
                "walkthrough exceeds max {MAX_STEPS_PER_SESSION} steps"
            )));
        }

        let session_id = Uuid::new_v4();
        let mut verified_steps = Vec::with_capacity(payload.steps.len());
        for step in payload.steps {
            verified_steps.push(self.verify_step(
                session_id,
                payload.workspace_id,
                step,
                reader,
            )?);
        }
        verified_steps.sort_by_key(|s| s.order);

        let now = now_unix_ms();
        let spotlight = verified_steps.first().map(|step| CodeSpotlight {
            session_id,
            workspace_id: Some(payload.workspace_id),
            source_pane_id: payload.source_pane_id,
            step_id: Some(step.id.clone()),
            target: step.primary_target.clone(),
            explanation: Some(step.title.clone()),
            dim_surrounding: true,
            updated_unix_ms: now,
        });

        let session = ReadingSession {
            session_id,
            workspace_id: payload.workspace_id,
            source_pane_id: payload.source_pane_id,
            title: payload.title,
            scope: payload.scope,
            summary: payload.summary,
            steps: verified_steps,
            spotlight,
            questions: Vec::new(),
            updated_unix_ms: now,
        };
        ensure_session_size(&session)?;
        self.insert_session(session.clone());
        Ok(session)
    }

    pub fn upsert_step(
        &mut self,
        payload: UpsertStepPayload,
        reader: &dyn WorkspaceFileReader,
    ) -> Result<ReadingSession, EngineError> {
        let workspace_id = self
            .sessions
            .get(&payload.session_id)
            .ok_or_else(|| EngineError::NotFound("reading session not found".into()))?
            .workspace_id;
        let verified = self.verify_step(payload.session_id, workspace_id, payload.step, reader)?;

        let session = self
            .sessions
            .get_mut(&payload.session_id)
            .expect("session checked above");
        let mut next = session.clone();
        if let Some(existing) = next.steps.iter_mut().find(|s| s.id == verified.id) {
            *existing = verified;
        } else {
            if next.steps.len() >= MAX_STEPS_PER_SESSION {
                return Err(EngineError::ResourceExhausted(format!(
                    "walkthrough exceeds max {MAX_STEPS_PER_SESSION} steps"
                )));
            }
            next.steps.push(verified);
        }
        next.steps.sort_by_key(|s| s.order);
        next.updated_unix_ms = now_unix_ms();
        ensure_session_size(&next)?;
        *session = next.clone();
        Ok(next)
    }

    fn insert_session(&mut self, session: ReadingSession) {
        let session_id = session.session_id;
        if self.sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = self.session_order.pop_front()
        {
            self.sessions.remove(&oldest);
            self.quick_sessions.retain(|_, sid| *sid != oldest);
            self.file_digests.retain(|(sid, _, _), _| *sid != oldest);
        }
        self.sessions.insert(session_id, session);
        self.session_order.push_back(session_id);
    }

    pub fn focus_code(
        &mut self,
        payload: FocusCodePayload,
        reader: &dyn WorkspaceFileReader,
    ) -> Result<FocusCodeOutcome, EngineError> {
        let target_session_id = match payload.session_id {
            Some(sid) => sid,
            None => {
                let workspace_id = payload.workspace_id.ok_or_else(|| {
                    EngineError::InvalidArgument(
                        "focus_code requires session_id or workspace_id".into(),
                    )
                })?;
                if let Some(&existing_id) = self.quick_sessions.get(&workspace_id)
                    && self.sessions.contains_key(&existing_id)
                {
                    existing_id
                } else {
                    let quick_id = Uuid::new_v4();
                    let title = payload
                        .target
                        .relative_path
                        .rsplit(['/', '\\'])
                        .find(|part| !part.is_empty())
                        .unwrap_or("Code Reader")
                        .chars()
                        .take(120)
                        .collect::<String>();
                    let quick_session = ReadingSession {
                        session_id: quick_id,
                        workspace_id,
                        source_pane_id: payload.source_pane_id,
                        title,
                        scope: ReadingScope::Files {
                            paths: vec![payload.target.relative_path.clone()],
                        },
                        summary: None,
                        steps: Vec::new(),
                        spotlight: None,
                        questions: Vec::new(),
                        updated_unix_ms: now_unix_ms(),
                    };
                    self.insert_session(quick_session);
                    self.quick_sessions.insert(workspace_id, quick_id);
                    quick_id
                }
            }
        };

        let (workspace_id, session_source_pane_id) = {
            let existing = self
                .sessions
                .get(&target_session_id)
                .ok_or_else(|| EngineError::NotFound("reading session not found".into()))?;
            (existing.workspace_id, existing.source_pane_id)
        };
        let verified =
            self.verify_pointer(target_session_id, workspace_id, payload.target, reader)?;
        let source_pane_id = payload.source_pane_id.or(session_source_pane_id);
        let spotlight = CodeSpotlight {
            session_id: target_session_id,
            workspace_id: Some(workspace_id),
            source_pane_id,
            step_id: payload.step_id,
            target: verified,
            explanation: payload.explanation,
            dim_surrounding: payload.dim_surrounding,
            updated_unix_ms: now_unix_ms(),
        };
        let session = self
            .sessions
            .get_mut(&target_session_id)
            .expect("session checked above");
        let mut next = session.clone();
        if source_pane_id.is_some() {
            next.source_pane_id = source_pane_id;
        }
        next.spotlight = Some(spotlight.clone());
        next.updated_unix_ms = spotlight.updated_unix_ms;
        ensure_session_size(&next)?;
        let updated_session = next.steps.is_empty().then(|| next.clone());
        *session = next;
        Ok(FocusCodeOutcome {
            spotlight,
            updated_session,
        })
    }

    pub fn get_session(&self, session_id: Uuid) -> Option<ReadingSession> {
        self.sessions.get(&session_id).cloned()
    }

    pub fn list_sessions(&self, workspace_id: Uuid) -> Vec<ReadingSession> {
        self.sessions
            .values()
            .filter(|s| s.workspace_id == workspace_id)
            .cloned()
            .collect()
    }

    pub fn update_reader_context(&mut self, mut ctx: UserReadingContext) -> UserReadingContext {
        ctx.updated_unix_ms = now_unix_ms();
        self.contexts.insert(ctx.workspace_id, ctx.clone());
        ctx
    }

    pub fn get_reader_context(&self, workspace_id: Uuid) -> Option<UserReadingContext> {
        self.contexts.get(&workspace_id).cloned()
    }

    pub fn add_user_question(
        &mut self,
        payload: AddUserQuestionPayload,
    ) -> Result<UserQuestionPin, EngineError> {
        if payload.question.trim().is_empty() || payload.question.len() > 4 * 1024 {
            return Err(EngineError::InvalidArgument(
                "question must be between 1 and 4096 bytes".into(),
            ));
        }
        let session = self
            .sessions
            .get_mut(&payload.session_id)
            .ok_or_else(|| EngineError::NotFound("reading session not found".into()))?;
        if session.questions.len() >= MAX_QUESTIONS_PER_SESSION {
            return Err(EngineError::ResourceExhausted(format!(
                "session exceeds max {MAX_QUESTIONS_PER_SESSION} questions"
            )));
        }
        let pin = UserQuestionPin {
            id: format!("q-{}", Uuid::new_v4().simple()),
            session_id: payload.session_id,
            relative_path: payload.relative_path,
            start_line: payload.start_line.max(1),
            end_line: payload.end_line.max(payload.start_line.max(1)),
            question: payload.question,
            answer: None,
            resolved: false,
            created_unix_ms: now_unix_ms(),
        };
        let mut next = session.clone();
        next.questions.push(pin.clone());
        next.updated_unix_ms = pin.created_unix_ms;
        ensure_session_size(&next)?;
        *session = next;
        Ok(pin)
    }

    pub fn list_user_questions(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<UserQuestionPin>, EngineError> {
        self.sessions
            .get(&session_id)
            .map(|s| s.questions.clone())
            .ok_or_else(|| EngineError::NotFound("reading session not found".into()))
    }

    pub fn resolve_user_question(
        &mut self,
        payload: ResolveUserQuestionPayload,
    ) -> Result<UserQuestionPin, EngineError> {
        let session = self
            .sessions
            .get_mut(&payload.session_id)
            .ok_or_else(|| EngineError::NotFound("reading session not found".into()))?;
        let Some(pin) = session
            .questions
            .iter_mut()
            .find(|q| q.id == payload.question_id)
        else {
            return Err(EngineError::NotFound("question not found".into()));
        };
        pin.resolved = true;
        if payload.answer.is_some() {
            pin.answer = payload.answer;
        }
        let out = pin.clone();
        session.updated_unix_ms = now_unix_ms();
        Ok(out)
    }

    pub fn set_step_completed(
        &mut self,
        payload: SetStepCompletedPayload,
    ) -> Result<ReadingSession, EngineError> {
        let session = self
            .sessions
            .get_mut(&payload.session_id)
            .ok_or_else(|| EngineError::NotFound("reading session not found".into()))?;
        let Some(step) = session.steps.iter_mut().find(|s| s.id == payload.step_id) else {
            return Err(EngineError::NotFound("step not found".into()));
        };
        step.completed = payload.completed;
        session.updated_unix_ms = now_unix_ms();
        Ok(session.clone())
    }

    fn verify_step(
        &mut self,
        session_id: Uuid,
        workspace_id: Uuid,
        mut step: WalkthroughStep,
        reader: &dyn WorkspaceFileReader,
    ) -> Result<WalkthroughStep, EngineError> {
        if step.id.trim().is_empty() || step.id.len() > 64 {
            return Err(EngineError::InvalidArgument("invalid step id".into()));
        }
        if step.markdown.len() > MAX_MARKDOWN_BYTES_PER_STEP {
            return Err(EngineError::ResourceExhausted(format!(
                "step markdown exceeds {MAX_MARKDOWN_BYTES_PER_STEP} bytes"
            )));
        }
        if step.callouts.len() > MAX_ANNOTATIONS_PER_STEP {
            return Err(EngineError::ResourceExhausted(format!(
                "step exceeds max {MAX_ANNOTATIONS_PER_STEP} annotations"
            )));
        }
        step.primary_target =
            self.verify_pointer(session_id, workspace_id, step.primary_target, reader)?;
        let mut verified_secondary = Vec::with_capacity(step.secondary_targets.len());
        for target in step.secondary_targets {
            verified_secondary.push(self.verify_pointer(
                session_id,
                workspace_id,
                target,
                reader,
            )?);
        }
        step.secondary_targets = verified_secondary;

        let mut verified_callouts: Vec<CodeCallout> = Vec::with_capacity(step.callouts.len());
        for mut callout in step.callouts {
            if let Ok(bytes) = reader.read_file(workspace_id, &callout.relative_path) {
                let text = String::from_utf8_lossy(&bytes);
                let (snapped, _, _, _) = snap_line_anchor(
                    &text,
                    callout.line,
                    callout.line,
                    callout.anchor_text.as_deref(),
                );
                callout.line = snapped;
            }
            verified_callouts.push(callout);
        }
        step.callouts = verified_callouts;
        Ok(step)
    }

    fn verify_pointer(
        &mut self,
        session_id: Uuid,
        workspace_id: Uuid,
        mut ptr: CodePointer,
        reader: &dyn WorkspaceFileReader,
    ) -> Result<CodePointer, EngineError> {
        let bytes = reader
            .read_file(workspace_id, &ptr.relative_path)
            .map_err(|err| {
                EngineError::InvalidArgument(format!(
                    "cannot verify '{}': {err}",
                    ptr.relative_path
                ))
            })?;
        let digest = sha256_hex(&bytes);
        let key = (session_id, workspace_id, ptr.relative_path.clone());
        let file_modified = match self.file_digests.get(&key) {
            Some(prev) => prev != &digest,
            None => {
                self.file_digests.insert(key, digest);
                false
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let (start, end, drifted, delta) = snap_line_anchor(
            &text,
            ptr.start_line,
            ptr.end_line,
            ptr.anchor_text.as_deref(),
        );
        ptr.start_line = start;
        ptr.end_line = end;
        ptr.drifted = drifted;
        ptr.snap_delta = delta;
        ptr.file_modified = file_modified;
        Ok(ptr)
    }
}

fn ensure_session_size(session: &ReadingSession) -> Result<(), EngineError> {
    let encoded = serde_json::to_vec(session)
        .map_err(|err| EngineError::InvalidArgument(format!("invalid session JSON: {err}")))?;
    if encoded.len() > MAX_SESSION_JSON_BYTES {
        return Err(EngineError::ResourceExhausted(format!(
            "reading session exceeds {MAX_SESSION_JSON_BYTES} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ReadingScope;

    struct MemoryFiles(BTreeMap<String, Vec<u8>>);
    impl WorkspaceFileReader for MemoryFiles {
        fn read_file(&self, _ws: Uuid, path: &str) -> Result<Vec<u8>, String> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| "not found".to_owned())
        }
    }

    #[test]
    fn snaps_line_anchor_within_window_and_flags_drift_and_modification() {
        let mut lines: Vec<String> = (1..=80).map(|i| format!("let v{i} = {i};")).collect();
        lines[24] = "pub fn handle_auth(token: &str) -> bool {".to_owned();
        let content = lines.join("\n");

        // Hint is off by +10 lines (line 15 instead of line 25); auto-snaps cleanly.
        let (s, e, drifted, delta) = snap_line_anchor(&content, 15, 17, Some("pub fn handle_auth"));
        assert_eq!((s, e, drifted, delta), (25, 27, false, 10));

        // Hint is outside ±30 lines (line 75 vs 25); flags drifted.
        let (_, _, drifted_far, delta_far) =
            snap_line_anchor(&content, 75, 76, Some("pub fn handle_auth"));
        assert!(drifted_far);
        assert_eq!(delta_far, 0);

        // File modification after session creation sets file_modified = true.
        let ws = Uuid::new_v4();
        let mut files = MemoryFiles(BTreeMap::from([(
            "src/auth.rs".into(),
            content.into_bytes(),
        )]));
        let mut engine = CodeGuideEngine::default();
        let session = engine
            .create_walkthrough(
                CreateWalkthroughPayload {
                    workspace_id: ws,
                    source_pane_id: None,
                    title: "Auth".into(),
                    scope: ReadingScope::Topic {
                        query: "auth".into(),
                    },
                    summary: None,
                    steps: vec![WalkthroughStep {
                        id: "s1".into(),
                        order: 1,
                        chapter: None,
                        title: "Entry".into(),
                        markdown: "Look here".into(),
                        primary_target: CodePointer {
                            relative_path: "src/auth.rs".into(),
                            start_line: 15,
                            end_line: 17,
                            anchor_text: Some("pub fn handle_auth".into()),
                            label: None,
                            git_ref: None,
                            drifted: false,
                            snap_delta: 0,
                            file_modified: false,
                        },
                        secondary_targets: Vec::new(),
                        callouts: Vec::new(),
                        completed: false,
                    }],
                },
                &files,
            )
            .unwrap();
        assert_eq!(session.steps[0].primary_target.start_line, 25);
        assert!(!session.steps[0].primary_target.file_modified);

        files
            .0
            .insert("src/auth.rs".into(), b"pub fn handle_auth() {}\n".to_vec());
        let outcome = engine
            .focus_code(
                FocusCodePayload {
                    session_id: Some(session.session_id),
                    workspace_id: None,
                    source_pane_id: None,
                    step_id: Some("s1".into()),
                    target: CodePointer {
                        relative_path: "src/auth.rs".into(),
                        start_line: 1,
                        end_line: 1,
                        anchor_text: None,
                        label: None,
                        git_ref: None,
                        drifted: false,
                        snap_delta: 0,
                        file_modified: false,
                    },
                    explanation: None,
                    dim_surrounding: true,
                },
                &files,
            )
            .unwrap();
        assert!(outcome.spotlight.target.file_modified);
    }

    #[test]
    fn standalone_focus_code_creates_and_reuses_implicit_session() {
        let ws = Uuid::new_v4();
        let source_pane = Uuid::new_v4();
        let files = MemoryFiles(BTreeMap::from([(
            "src/main.rs".into(),
            b"fn first() {}\nfn target() {}\n".to_vec(),
        )]));
        let mut engine = CodeGuideEngine::default();
        let first = engine
            .focus_code(
                FocusCodePayload {
                    session_id: None,
                    workspace_id: Some(ws),
                    source_pane_id: Some(source_pane),
                    step_id: None,
                    target: CodePointer {
                        relative_path: "src/main.rs".into(),
                        start_line: 1,
                        end_line: 1,
                        anchor_text: Some("fn target".into()),
                        label: None,
                        git_ref: None,
                        drifted: false,
                        snap_delta: 0,
                        file_modified: false,
                    },
                    explanation: Some("Entry function".into()),
                    dim_surrounding: true,
                },
                &files,
            )
            .unwrap();
        assert_eq!(first.spotlight.workspace_id, Some(ws));
        assert_eq!(first.spotlight.source_pane_id, Some(source_pane));
        assert_eq!(first.spotlight.target.start_line, 2);
        assert!(first.updated_session.is_some());

        let second = engine
            .focus_code(
                FocusCodePayload {
                    session_id: None,
                    workspace_id: Some(ws),
                    source_pane_id: None,
                    step_id: None,
                    target: CodePointer {
                        relative_path: "src/main.rs".into(),
                        start_line: 1,
                        end_line: 1,
                        anchor_text: None,
                        label: None,
                        git_ref: None,
                        drifted: false,
                        snap_delta: 0,
                        file_modified: false,
                    },
                    explanation: Some("Top function".into()),
                    dim_surrounding: false,
                },
                &files,
            )
            .unwrap();
        assert_eq!(second.spotlight.session_id, first.spotlight.session_id);
        assert_eq!(second.spotlight.source_pane_id, Some(source_pane));
    }

    #[test]
    fn enforces_step_annotation_and_markdown_caps() {
        let ws = Uuid::new_v4();
        let files = MemoryFiles(BTreeMap::from([("a.rs".into(), b"fn a() {}\n".to_vec())]));
        let mut engine = CodeGuideEngine::default();
        let mk_step = |id: &str, order: u32, md_len: usize, callouts: usize| WalkthroughStep {
            id: id.into(),
            order,
            chapter: None,
            title: id.into(),
            markdown: "x".repeat(md_len),
            primary_target: CodePointer {
                relative_path: "a.rs".into(),
                start_line: 1,
                end_line: 1,
                anchor_text: None,
                label: None,
                git_ref: None,
                drifted: false,
                snap_delta: 0,
                file_modified: false,
            },
            secondary_targets: Vec::new(),
            callouts: (0..callouts)
                .map(|i| CodeCallout {
                    id: format!("c{i}"),
                    relative_path: "a.rs".into(),
                    line: 1,
                    kind: crate::protocol::CalloutKind::Note,
                    title: "t".into(),
                    body: "b".into(),
                    anchor_text: None,
                    collapsed: false,
                })
                .collect(),
            completed: false,
        };

        assert!(
            engine
                .create_walkthrough(
                    CreateWalkthroughPayload {
                        workspace_id: ws,
                        source_pane_id: None,
                        title: "Too big md".into(),
                        scope: ReadingScope::Files {
                            paths: vec!["a.rs".into()],
                        },
                        summary: None,
                        steps: vec![mk_step("s1", 1, MAX_MARKDOWN_BYTES_PER_STEP + 1, 0)],
                    },
                    &files,
                )
                .is_err()
        );
        assert!(
            engine
                .create_walkthrough(
                    CreateWalkthroughPayload {
                        workspace_id: ws,
                        source_pane_id: None,
                        title: "Too many callouts".into(),
                        scope: ReadingScope::Files {
                            paths: vec!["a.rs".into()],
                        },
                        summary: None,
                        steps: vec![mk_step("s1", 1, 10, MAX_ANNOTATIONS_PER_STEP + 1)],
                    },
                    &files,
                )
                .is_err()
        );
        let too_many_steps: Vec<_> = (0..=MAX_STEPS_PER_SESSION)
            .map(|i| mk_step(&format!("s{i}"), i as u32, 4, 0))
            .collect();
        assert!(
            engine
                .create_walkthrough(
                    CreateWalkthroughPayload {
                        workspace_id: ws,
                        source_pane_id: None,
                        title: "Too many steps".into(),
                        scope: ReadingScope::Files {
                            paths: vec!["a.rs".into()],
                        },
                        summary: None,
                        steps: too_many_steps,
                    },
                    &files,
                )
                .is_err()
        );
    }
}
