use std::collections::{BTreeMap, VecDeque};

use base64::{Engine, engine::general_purpose};
use corvid_protocol::wire::{ProgramPhase, ProgramStatus, ProgramWaitKind};

const FRAME_LIMIT: usize = 4096;
const RECORD_LIMIT: usize = 64;
const MAX_TRANSITIONS: usize = 64;
const QUERY_REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Prompt,
    Reset,
}

#[derive(Default)]
pub(super) struct Programs {
    tail: VecDeque<u8>,
    awaiting_st: Option<Command>,
    records: Vec<(String, Report)>,
    received_status: bool,
    synthetic_summary: bool,
    last_summary: Option<ProgramStatus>,
    transitions: VecDeque<Option<ProgramStatus>>,
}

enum Command {
    Query,
    Clear(String),
    Report(String, Report),
    Progress(Option<Report>),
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
    pub(super) fn advance(
        &mut self,
        bytes: &[u8],
        event: Option<Event>,
    ) -> (Option<&'static [u8]>, Option<&'static [u8]>) {
        if bytes.is_empty() {
            return (None, None);
        }
        let mut prefix_reply = None;
        let mut suffix_reply = None;
        if let Some(command) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            prefix_reply = self.apply(command);
        }

        let bytes = &bytes[bytes.len().saturating_sub(FRAME_LIMIT)..];
        let excess = (self.tail.len() + bytes.len()).saturating_sub(FRAME_LIMIT);
        self.tail.drain(..excess);
        self.tail.extend(bytes);
        match event {
            Some(Event::Osc) => {
                let Some((command, complete)) = self.decode() else {
                    return (prefix_reply, None);
                };
                if complete {
                    suffix_reply = self.apply(command);
                } else {
                    self.awaiting_st = Some(command);
                }
            }
            Some(Event::Prompt) => self.expire_active(),
            Some(Event::Reset) => {
                self.records.clear();
                self.received_status = false;
                self.synthetic_summary = false;
                self.record_transition();
            }
            None => {}
        }
        (prefix_reply, suffix_reply)
    }

    pub(super) fn take_transitions(&mut self) -> Vec<Option<ProgramStatus>> {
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

    fn decode(&mut self) -> Option<(Command, bool)> {
        let (terminator, body) = self.tail.make_contiguous().split_last()?;
        let complete = match terminator {
            b'\x07' => true,
            b'\x1b' => false,
            _ => return None,
        };
        let start = body.iter().rposition(|byte| *byte == b'\x1b')?;
        let body = body[start..].strip_prefix(b"\x1b]")?;
        let raw = std::str::from_utf8(body).ok()?;
        if raw.bytes().any(|byte| byte.is_ascii_control()) || body.len() + 4 > FRAME_LIMIT {
            return None;
        }
        let command = raw
            .strip_prefix("7501;")
            .and_then(parse_status)
            .or_else(|| raw.strip_prefix("9;4;").and_then(parse_progress))?;
        Some((command, complete))
    }

    fn apply(&mut self, command: Command) -> Option<&'static [u8]> {
        match command {
            Command::Query => return Some(QUERY_REPLY),
            Command::Clear(id) => {
                self.use_7501();
                self.records.retain(|(existing, _)| {
                    !id.is_empty()
                        && existing != &id
                        && !existing
                            .strip_prefix(&id)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                });
            }
            Command::Report(id, report) => {
                self.use_7501();
                self.replace(id, report);
            }
            Command::Progress(report) if !self.received_status => {
                if let Some(report) = report {
                    self.replace(String::new(), report);
                } else {
                    self.records.clear();
                }
            }
            Command::Progress(_) => {}
        }
        self.record_transition();
        None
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

    pub(super) fn from_summary(status: Option<ProgramStatus>) -> Self {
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

    pub(super) fn expire_active(&mut self) {
        self.records
            .retain(|(_, report)| !matches!(report.phase, Phase::Working | Phase::Blocked));
        self.record_transition();
    }

    pub(super) fn summary(&self) -> Option<ProgramStatus> {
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
        self.wire().summary_priority()
    }
}

fn parse_status(raw: &str) -> Option<Command> {
    if raw == "?" {
        return Some(Command::Query);
    }
    let mut fields = BTreeMap::new();
    for pair in raw.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.len() > 16 {
            return None;
        }
        if !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
        {
            fields.insert(key, value);
        }
    }
    let id = fields.get("id").copied();
    if id.is_some_and(|id| !valid_id(id)) {
        return None;
    }
    let app = fields.get("app").copied().unwrap_or_default();
    if app.len() > 32 {
        return None;
    }
    let title = decode_text(fields.get("title").copied().unwrap_or_default(), 256, 192)?;
    let message = decode_text(fields.get("msg").copied().unwrap_or_default(), 2732, 2048)?;
    let session_id = if let Some(encoded) = fields.get("session_b64").copied() {
        let decoded = decode_text(encoded, 384, 256)?;
        valid_session_id(&decoded).then_some(decoded)
    } else if let Some(raw_session) = fields.get("session").copied() {
        valid_session_id(raw_session).then(|| raw_session.to_owned())
    } else {
        None
    };
    let id = id.unwrap_or_default().to_owned();
    let phase = match *fields.get("state")? {
        "clear" => return Some(Command::Clear(id)),
        "idle" => Phase::Idle,
        "working" => Phase::Working,
        "blocked" => Phase::Blocked,
        "done" => Phase::Done,
        "error" => Phase::Error,
        _ => return None,
    };
    let wait = match (phase, fields.get("kind").copied()) {
        (Phase::Blocked, Some("permission")) => Wait::Permission,
        (Phase::Blocked, Some("question")) => Wait::Question,
        (Phase::Blocked, Some("auth")) => Wait::Auth,
        _ => Wait::Unspecified,
    };
    let progress = match phase {
        Phase::Working | Phase::Blocked => fields.get("progress").and_then(|value| percent(value)),
        _ => None,
    };
    Some(Command::Report(
        id,
        Report {
            phase,
            wait,
            progress,
            app: if app
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.+".contains(&byte) && byte != b'+')
            {
                app.to_owned()
            } else {
                String::new()
            },
            title,
            message,
            session_id,
        },
    ))
}

fn valid_session_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && !id.bytes().any(|byte| {
            byte.is_ascii_control() || byte.is_ascii_whitespace() || matches!(byte, b'/' | b'\\')
        })
}

fn valid_id(id: &str) -> bool {
    let parts = id.split('/');
    id.len() <= 128
        && parts.clone().count() <= 8
        && parts.into_iter().all(|part| {
            (1..=32).contains(&part.len())
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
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
    Some(
        text.chars()
            .filter(|ch| !super::super::is_bidi_control(*ch))
            .collect(),
    )
}

fn percent(value: &str) -> Option<u8> {
    let value = value.parse::<u8>().ok()?;
    (value <= 100).then_some(value)
}

fn parse_progress(value: &str) -> Option<Command> {
    let (mode, value) = value.split_once(';').unwrap_or((value, ""));
    let phase = match mode {
        "0" => return Some(Command::Progress(None)),
        "1" | "3" => Phase::Working,
        "2" => Phase::Error,
        "4" => Phase::Blocked,
        _ => return None,
    };
    Some(Command::Progress(Some(Report {
        phase,
        wait: Wait::Unspecified,
        progress: if mode == "3" { None } else { percent(value) },
        app: String::new(),
        title: String::new(),
        message: String::new(),
        session_id: None,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc_7501_session_and_rejects_invalid_ids() {
        let mut programs = Programs::default();
        programs.advance(
            b"\x1b]7501;state=working:app=claude:session=sess-7501\x07",
            Some(Event::Osc),
        );
        let summary = programs.summary().expect("summary");
        assert_eq!(summary.app, "claude");
        assert_eq!(summary.session_id.as_deref(), Some("sess-7501"));

        let b64 = general_purpose::STANDARD_NO_PAD.encode("sess_b64_99");
        let mut programs_b64 = Programs::default();
        programs_b64.advance(
            format!("\x1b]7501;state=working:app=codex:session_b64={b64}\x07").as_bytes(),
            Some(Event::Osc),
        );
        assert_eq!(
            programs_b64.summary().unwrap().session_id.as_deref(),
            Some("sess_b64_99")
        );

        let mut programs_bad = Programs::default();
        programs_bad.advance(
            b"\x1b]7501;state=working:app=claude:session=bad/id\x07",
            Some(Event::Osc),
        );
        assert_eq!(programs_bad.summary().unwrap().session_id, None);
    }
}
