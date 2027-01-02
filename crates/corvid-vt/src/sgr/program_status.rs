//! Passive `OSC 7501` program status tracking with `OSC 9;4` progress fallback.
//!
//! Tracks `OSC 9;4` progress indicators as fallback status only until an
//! explicit `OSC 7501` report arrives on the PTY; full terminal reset (`RIS`)
//! clears active records and restores fallback eligibility.

use std::collections::VecDeque;

use base64::{Engine, engine::general_purpose};
use corvid_ghostty_vt::terminal::{
    ProgramStatusKind, ProgramStatusReport, ProgramStatusState, ProgressState,
};
use corvid_protocol::wire::{ProgramPhase, ProgramStatus, ProgramWaitKind};

const RECORD_LIMIT: usize = 64;
const MAX_TRANSITIONS: usize = 64;

#[derive(Default)]
pub(crate) struct Programs {
    records: Vec<(String, Report)>,
    received_status: bool,
    synthetic_summary: bool,
    last_summary: Option<ProgramStatus>,
    transitions: VecDeque<Option<ProgramStatus>>,
}

#[derive(Clone, Copy)]
enum Phase {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

#[derive(Clone, Copy, Default)]
enum Wait {
    #[default]
    Unspecified,
    Permission,
    Question,
    Auth,
}

struct Report {
    phase: Phase,
    wait: Wait,
    progress: Option<u8>,
    app: String,
    title: String,
    message: String,
    session_id: Option<String>,
}

impl Programs {
    pub(crate) fn apply_program_status(
        &mut self,
        report: ProgramStatusReport,
        session_hint: Option<String>,
    ) {
        self.use_7501();
        if report.state == ProgramStatusState::Clear {
            let id = report.id;
            self.records.retain(|(existing, _)| {
                !id.is_empty()
                    && existing != &id
                    && !existing
                        .strip_prefix(&id)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
            self.record_transition();
            return;
        }
        let phase = match report.state {
            ProgramStatusState::Idle => Phase::Idle,
            ProgramStatusState::Working => Phase::Working,
            ProgramStatusState::Blocked => Phase::Blocked,
            ProgramStatusState::Done => Phase::Done,
            ProgramStatusState::Error => Phase::Error,
            ProgramStatusState::Clear => unreachable!(),
        };
        let wait = match (phase, report.kind) {
            (Phase::Blocked, ProgramStatusKind::Permission) => Wait::Permission,
            (Phase::Blocked, ProgramStatusKind::Question) => Wait::Question,
            (Phase::Blocked, ProgramStatusKind::Auth) => Wait::Auth,
            _ => Wait::Unspecified,
        };
        let progress = match phase {
            Phase::Working | Phase::Blocked => report.progress.filter(|&value| value <= 100),
            _ => None,
        };
        self.replace(
            report.id,
            Report {
                phase,
                wait,
                progress,
                app: report.app,
                title: strip_bidi_controls(&report.title),
                message: strip_bidi_controls(&report.message),
                session_id: session_hint,
            },
        );
        self.record_transition();
    }

    pub(crate) fn apply_progress(&mut self, state: ProgressState, progress: Option<u8>) {
        if self.received_status {
            return;
        }
        let report = match state {
            ProgressState::Remove => None,
            ProgressState::Set => Some((Phase::Working, progress.filter(|&value| value <= 100))),
            ProgressState::Error => Some((Phase::Error, progress.filter(|&value| value <= 100))),
            ProgressState::Indeterminate => Some((Phase::Working, None)),
            ProgressState::Pause => Some((Phase::Blocked, progress.filter(|&value| value <= 100))),
        };
        match report {
            Some((phase, progress)) => self.replace(
                String::new(),
                Report {
                    phase,
                    wait: Wait::Unspecified,
                    progress,
                    app: String::new(),
                    title: String::new(),
                    message: String::new(),
                    session_id: None,
                },
            ),
            None => self.records.clear(),
        }
        self.record_transition();
    }

    pub(crate) fn reset(&mut self) {
        self.records.clear();
        self.received_status = false;
        self.synthetic_summary = false;
        self.record_transition();
    }

    pub(crate) fn take_transitions(&mut self) -> Vec<Option<ProgramStatus>> {
        self.transitions.drain(..).collect()
    }

    fn record_transition(&mut self) {
        let next = self.summary();
        if next != self.last_summary {
            if self.transitions.len() >= MAX_TRANSITIONS {
                if let Some(index) = self.transitions.iter().position(|item| {
                    item.as_ref()
                        .is_some_and(|status| status.phase == ProgramPhase::Working as i32)
                }) {
                    self.transitions.remove(index);
                } else {
                    self.transitions.pop_front();
                }
            }
            self.transitions.push_back(next.clone());
            self.last_summary = next;
        }
    }

    fn use_7501(&mut self) {
        if !self.received_status {
            self.records.clear();
            self.received_status = true;
        }
        if self.synthetic_summary {
            self.records.retain(|(existing, _)| !existing.is_empty());
            self.synthetic_summary = false;
        }
    }

    fn replace(&mut self, id: String, report: Report) {
        self.records.retain(|(existing, _)| existing != &id);
        if self.records.len() == RECORD_LIMIT {
            self.records.remove(0);
        }
        self.records.push((id, report));
    }

    pub(crate) fn from_summary(status: Option<ProgramStatus>) -> Self {
        let mut programs = Self::default();
        if let Some(status) = status {
            let phase = match ProgramPhase::try_from(status.phase).unwrap_or(ProgramPhase::Idle) {
                ProgramPhase::Idle => Phase::Idle,
                ProgramPhase::Working => Phase::Working,
                ProgramPhase::Blocked => Phase::Blocked,
                ProgramPhase::Done => Phase::Done,
                ProgramPhase::Error | ProgramPhase::Unspecified => Phase::Error,
            };
            let wait = match ProgramWaitKind::try_from(status.wait_kind)
                .unwrap_or(ProgramWaitKind::Unspecified)
            {
                ProgramWaitKind::Unspecified => Wait::Unspecified,
                ProgramWaitKind::Permission => Wait::Permission,
                ProgramWaitKind::Question => Wait::Question,
                ProgramWaitKind::Auth => Wait::Auth,
            };
            let progress = status
                .progress
                .and_then(|value| u8::try_from(value).ok())
                .map(|value| value.min(100));
            programs.received_status = status.osc_7501;
            programs.synthetic_summary = status.osc_7501;
            programs.records.push((
                String::new(),
                Report {
                    phase,
                    wait,
                    progress,
                    app: status.app.clone(),
                    title: status.title.clone(),
                    message: status.message.clone(),
                    session_id: status.session_id.clone(),
                },
            ));
            programs.last_summary = Some(status);
        }
        programs
    }

    pub(crate) fn expire_active(&mut self) {
        self.records
            .retain(|(_, report)| !matches!(report.phase, Phase::Working | Phase::Blocked));
        self.record_transition();
    }

    pub(crate) fn summary(&self) -> Option<ProgramStatus> {
        let (id, report) = self
            .records
            .iter()
            .max_by_key(|(_, report)| report.phase.priority())?;
        let app = if report.app.is_empty() {
            let mut parent = id.as_str();
            loop {
                if parent.is_empty() {
                    break String::new();
                }
                parent = parent.rsplit_once('/').map_or("", |(head, _)| head);
                if let Some((_, report)) = self
                    .records
                    .iter()
                    .find(|(id, report)| id == parent && !report.app.is_empty())
                {
                    break report.app.clone();
                }
            }
        } else {
            report.app.clone()
        };
        Some(ProgramStatus {
            phase: report.phase.wire() as i32,
            wait_kind: match report.wait {
                Wait::Unspecified => ProgramWaitKind::Unspecified,
                Wait::Permission => ProgramWaitKind::Permission,
                Wait::Question => ProgramWaitKind::Question,
                Wait::Auth => ProgramWaitKind::Auth,
            } as i32,
            progress: report.progress.map(u32::from),
            app,
            title: report.title.clone(),
            message: report.message.clone(),
            osc_7501: self.received_status,
            session_id: report.session_id.clone(),
        })
    }
}

impl Phase {
    fn wire(self) -> ProgramPhase {
        match self {
            Self::Idle => ProgramPhase::Idle,
            Self::Working => ProgramPhase::Working,
            Self::Blocked => ProgramPhase::Blocked,
            Self::Done => ProgramPhase::Done,
            Self::Error => ProgramPhase::Error,
        }
    }

    fn priority(self) -> u8 {
        match self {
            Self::Blocked => 5,
            Self::Error => 4,
            Self::Working => 3,
            Self::Done => 2,
            Self::Idle => 1,
        }
    }
}

/// Extract Corvid's extension `session=` or `session_b64=` hint from an
/// `OSC 7501` payload (after the `7501;` prefix).
pub(in crate::sgr) fn parse_osc7501_session(raw: &str) -> Option<String> {
    let mut raw_session = None;
    let mut encoded_session = None;
    for pair in raw.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.len() > 16 {
            return None;
        }
        if value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
        {
            match key {
                "session_b64" => encoded_session = Some(value),
                "session" => raw_session = Some(value),
                _ => {}
            }
        }
    }
    if let Some(encoded) = encoded_session {
        let decoded = decode_text(encoded, 384, 256)?;
        valid_session_id(&decoded).then_some(decoded)
    } else if let Some(raw_session) = raw_session {
        valid_session_id(raw_session).then(|| raw_session.to_owned())
    } else {
        None
    }
}

fn valid_session_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && !id.bytes().any(|byte| {
            byte.is_ascii_control() || byte.is_ascii_whitespace() || matches!(byte, b'/' | b'\\')
        })
}

fn decode_text(encoded: &str, encoded_limit: usize, decoded_limit: usize) -> Option<String> {
    if encoded.len() > encoded_limit {
        return None;
    }
    let engine = if encoded.ends_with('=') {
        &general_purpose::STANDARD
    } else {
        &general_purpose::STANDARD_NO_PAD
    };
    let text = String::from_utf8(engine.decode(encoded).ok()?).ok()?;
    if text.len() > decoded_limit || text.chars().any(char::is_control) {
        return None;
    }
    Some(strip_bidi_controls(&text))
}

fn strip_bidi_controls(text: &str) -> String {
    text.chars()
        .filter(|ch| !super::super::is_bidi_control(*ch))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc_7501_session_and_rejects_invalid_ids() {
        assert_eq!(
            parse_osc7501_session("state=working:app=claude:session=sess-7501").as_deref(),
            Some("sess-7501")
        );

        let b64 = general_purpose::STANDARD_NO_PAD.encode("sess_b64_99");
        assert_eq!(
            parse_osc7501_session(&format!("state=working:app=codex:session_b64={b64}")).as_deref(),
            Some("sess_b64_99")
        );

        assert_eq!(
            parse_osc7501_session("state=working:app=claude:session=bad/id"),
            None
        );

        let mut programs = Programs::default();
        programs.apply_program_status(
            ProgramStatusReport {
                state: ProgramStatusState::Working,
                kind: ProgramStatusKind::None,
                progress: Some(42),
                id: String::new(),
                app: "claude".into(),
                title: String::new(),
                message: "hi\u{202e}!".into(),
            },
            Some("sess-7501".into()),
        );
        let summary = programs.summary().expect("summary");
        assert_eq!(summary.app, "claude");
        assert_eq!(summary.progress, Some(42));
        assert_eq!(summary.message, "hi!");
        assert_eq!(summary.session_id.as_deref(), Some("sess-7501"));
    }
}
