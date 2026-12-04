use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use corvid_protocol::wire::{TerminalNotification, TerminalNotificationAction};
use corvid_protocol::{
    TERMINAL_NOTIFICATION_MAX_BODY_BYTES, TERMINAL_NOTIFICATION_MAX_ID_BYTES,
    TERMINAL_NOTIFICATION_MAX_TITLE_BYTES, valid_terminal_notification,
};

const FRAME_LIMIT: usize = 4096;
const PENDING_LIMIT: usize = 8;
const BUILDER_LIMIT: usize = 4;
const RATE_LIMIT_COUNT: usize = 5;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct Notifications {
    tail: VecDeque<u8>,
    awaiting_st: Option<Command>,
    builders: HashMap<String, Builder>,
    builder_order: VecDeque<String>,
    pending: Vec<TerminalNotification>,
    recent_shows: VecDeque<Instant>,
}

#[derive(Default)]
struct Builder {
    title: String,
    body: String,
}

enum Command {
    Simple {
        title: String,
        body: String,
    },
    Kitty {
        id: String,
        done: bool,
        part: KittyPart,
        payload: String,
    },
}

enum KittyPart {
    Title,
    Body,
    Close,
    Query,
}

impl Notifications {
    pub(super) fn advance(
        &mut self,
        bytes: &[u8],
        event: Option<Event>,
    ) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        if bytes.is_empty() {
            return (None, None);
        }
        let mut prefix_reply = None;
        let mut suffix_reply = None;
        if let Some(command) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            prefix_reply = self.apply(command, Instant::now());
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
                    suffix_reply = self.apply(command, Instant::now());
                } else {
                    self.awaiting_st = Some(command);
                }
            }
            Some(Event::Reset) => {
                self.awaiting_st = None;
                self.builders.clear();
                self.builder_order.clear();
                self.pending.clear();
            }
            None => {}
        }
        (prefix_reply, suffix_reply)
    }

    pub(super) fn push_desktop_notification(&mut self, title: String, body: String, now: Instant) {
        let mut bounded_title = String::new();
        append_bounded(
            &mut bounded_title,
            &sanitize_single_line(&title),
            TERMINAL_NOTIFICATION_MAX_TITLE_BYTES,
        );
        let mut bounded_body = String::new();
        append_bounded(
            &mut bounded_body,
            &sanitize_multiline(&body),
            TERMINAL_NOTIFICATION_MAX_BODY_BYTES,
        );
        if bounded_title.is_empty() && bounded_body.is_empty() {
            return;
        }
        if bounded_title.is_empty() {
            let mut promoted = String::new();
            append_bounded(
                &mut promoted,
                &sanitize_single_line(&body),
                TERMINAL_NOTIFICATION_MAX_TITLE_BYTES,
            );
            self.push_show(String::new(), promoted, String::new(), now);
        } else {
            self.push_show(String::new(), bounded_title, bounded_body, now);
        }
    }

    pub(super) fn take(&mut self) -> Vec<TerminalNotification> {
        std::mem::take(&mut self.pending)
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
        if body.len() + 4 > FRAME_LIMIT {
            return None;
        }
        let raw = std::str::from_utf8(body).ok()?;
        let command = parse_osc9(raw)
            .or_else(|| parse_osc777(raw))
            .or_else(|| parse_osc99(raw))?;
        Some((command, complete))
    }

    fn apply(&mut self, command: Command, now: Instant) -> Option<Vec<u8>> {
        match command {
            Command::Simple { title, body } => {
                self.push_show(String::new(), title, body, now);
                None
            }
            Command::Kitty {
                id,
                done,
                part,
                payload,
            } => match part {
                KittyPart::Query => Some(format_osc99_query_reply(&id)),
                KittyPart::Close => {
                    self.builders.remove(&id);
                    self.builder_order.retain(|item| item != &id);
                    if !id.is_empty() {
                        self.enqueue(TerminalNotification {
                            id,
                            action: TerminalNotificationAction::Close.into(),
                            ..Default::default()
                        });
                    }
                    None
                }
                KittyPart::Title | KittyPart::Body => {
                    if !self.builders.contains_key(&id) {
                        while self.builder_order.len() >= BUILDER_LIMIT {
                            if let Some(oldest) = self.builder_order.pop_front() {
                                self.builders.remove(&oldest);
                            }
                        }
                        self.builder_order.push_back(id.clone());
                        self.builders.insert(id.clone(), Builder::default());
                    }
                    let builder = self.builders.get_mut(&id).expect("inserted builder");
                    match part {
                        KittyPart::Title => append_bounded(
                            &mut builder.title,
                            &sanitize_single_line(&payload),
                            TERMINAL_NOTIFICATION_MAX_TITLE_BYTES,
                        ),
                        KittyPart::Body => append_bounded(
                            &mut builder.body,
                            &sanitize_multiline(&payload),
                            TERMINAL_NOTIFICATION_MAX_BODY_BYTES,
                        ),
                        KittyPart::Close | KittyPart::Query => unreachable!(),
                    }
                    if done {
                        let finished = self.builders.remove(&id).unwrap_or_default();
                        self.builder_order.retain(|item| item != &id);
                        self.push_show(id, finished.title, finished.body, now);
                    }
                    None
                }
            },
        }
    }

    fn push_show(&mut self, id: String, title: String, body: String, now: Instant) {
        while self
            .recent_shows
            .front()
            .is_some_and(|earlier| now.saturating_duration_since(*earlier) >= RATE_LIMIT_WINDOW)
        {
            self.recent_shows.pop_front();
        }
        if self.recent_shows.len() >= RATE_LIMIT_COUNT {
            return;
        }
        let notification = TerminalNotification {
            id,
            title,
            body,
            action: TerminalNotificationAction::Show.into(),
            ..Default::default()
        };
        if !valid_terminal_notification(&notification) {
            return;
        }
        self.recent_shows.push_back(now);
        self.enqueue(notification);
    }

    fn enqueue(&mut self, notification: TerminalNotification) {
        if !valid_terminal_notification(&notification) {
            return;
        }
        if self.pending.len() >= PENDING_LIMIT {
            self.pending.remove(0);
        }
        self.pending.push(notification);
    }
}

fn parse_osc9(raw: &str) -> Option<Command> {
    let message = raw.strip_prefix("9;")?;
    if message.starts_with("4;") || message.starts_with("9;") || message == "4" || message == "9" {
        return None;
    }
    let title = truncate_utf8(
        &sanitize_single_line(message),
        TERMINAL_NOTIFICATION_MAX_TITLE_BYTES,
    );
    (!title.is_empty()).then(|| Command::Simple {
        title,
        body: String::new(),
    })
}

fn parse_osc777(raw: &str) -> Option<Command> {
    let rest = raw.strip_prefix("777;notify;")?;
    let (raw_title, raw_body) = match rest.split_once(';') {
        Some((title, body)) => (title, body),
        None => (rest, ""),
    };
    let title = truncate_utf8(
        &sanitize_single_line(raw_title),
        TERMINAL_NOTIFICATION_MAX_TITLE_BYTES,
    );
    let body = truncate_utf8(
        &sanitize_multiline(raw_body),
        TERMINAL_NOTIFICATION_MAX_BODY_BYTES,
    );
    (!title.is_empty() || !body.is_empty()).then_some(Command::Simple { title, body })
}

fn parse_osc99(raw: &str) -> Option<Command> {
    let rest = raw.strip_prefix("99;")?;
    let (meta, payload) = rest.split_once(';')?;
    let mut id = String::new();
    let mut done = true;
    let mut part = KittyPart::Title;
    let mut base64 = false;

    for pair in meta.split(':').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=')?;
        match key {
            "i" => {
                id = truncate_utf8(
                    &sanitize_single_line(value),
                    TERMINAL_NOTIFICATION_MAX_ID_BYTES,
                );
            }
            "d" => match value {
                "0" => done = false,
                "1" => done = true,
                _ => return None,
            },
            "p" => match value {
                "title" => part = KittyPart::Title,
                "body" => part = KittyPart::Body,
                "close" => part = KittyPart::Close,
                "?" => part = KittyPart::Query,
                _ => return None,
            },
            "e" => match value {
                "0" => base64 = false,
                "1" => base64 = true,
                _ => return None,
            },
            _ => {}
        }
    }

    let payload = if base64 {
        let decoded = STANDARD.decode(payload.as_bytes()).ok()?;
        String::from_utf8(decoded).ok()?
    } else {
        payload.to_string()
    };

    Some(Command::Kitty {
        id,
        done,
        part,
        payload,
    })
}

fn format_osc99_query_reply(id: &str) -> Vec<u8> {
    let safe_id: String = id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .take(TERMINAL_NOTIFICATION_MAX_ID_BYTES)
        .collect();
    if safe_id.is_empty() {
        b"\x1b]99;p=?;p=title,body,close,?:e=0,1\x1b\\".to_vec()
    } else {
        format!("\x1b]99;i={safe_id}:p=?;p=title,body,close,?:e=0,1\x1b\\").into_bytes()
    }
}

fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() && *ch != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

fn sanitize_multiline(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|ch| if ch == '\r' { '\n' } else { ch })
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

fn append_bounded(target: &mut String, addition: &str, max_bytes: usize) {
    if addition.is_empty() || target.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - target.len();
    let slice = truncate_utf8(addition, remaining);
    target.push_str(&slice);
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}
