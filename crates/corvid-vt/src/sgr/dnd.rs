use std::collections::VecDeque;

use corvid_protocol::dnd::{MAX_DND_MIME_BYTES, MAX_DND_MIMES};
use corvid_protocol::wire::TerminalDndRequest;

const FRAME_LIMIT: usize = 4096;
const MAX_PENDING_REQUESTS: usize = 16;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct DndState {
    tail: VecDeque<u8>,
    awaiting_st: Option<DndCommand>,
    accept_mimes: Vec<String>,
    pending_requests: Vec<TerminalDndRequest>,
}

enum DndCommand {
    Register(Vec<String>),
    Unregister,
    Request(TerminalDndRequest),
}

impl DndState {
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(command) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            self.apply(command);
        }

        let bytes = &bytes[bytes.len().saturating_sub(FRAME_LIMIT)..];
        let excess = (self.tail.len() + bytes.len()).saturating_sub(FRAME_LIMIT);
        self.tail.drain(..excess);
        self.tail.extend(bytes);

        match event {
            Some(Event::Osc) => {
                let Some((command, complete)) = self.decode() else {
                    return;
                };
                if complete {
                    self.apply(command);
                } else {
                    self.awaiting_st = Some(command);
                }
            }
            Some(Event::Reset) => {
                self.awaiting_st = None;
                self.accept_mimes.clear();
                self.pending_requests.clear();
            }
            None => {}
        }
    }

    pub(super) fn accept_mimes(&self) -> Vec<String> {
        self.accept_mimes.clone()
    }

    pub(super) fn take_requests(&mut self) -> Vec<TerminalDndRequest> {
        std::mem::take(&mut self.pending_requests)
    }

    fn decode(&mut self) -> Option<(DndCommand, bool)> {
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
        let command = parse_osc72(raw)?;
        Some((command, complete))
    }

    fn apply(&mut self, command: DndCommand) {
        match command {
            DndCommand::Register(mimes) => self.accept_mimes = mimes,
            DndCommand::Unregister => self.accept_mimes.clear(),
            DndCommand::Request(request) => {
                if self.pending_requests.len() >= MAX_PENDING_REQUESTS {
                    self.pending_requests.remove(0);
                }
                self.pending_requests.push(request);
            }
        }
    }
}

fn parse_osc72(raw: &str) -> Option<DndCommand> {
    let rest = raw.strip_prefix("72;")?;
    let (meta, payload) = rest.split_once(';').unwrap_or((rest, ""));
    let mut kind: Option<&str> = None;
    let mut x: Option<u32> = None;
    let mut y: Option<u32> = None;
    let mut o: Option<u32> = None;
    for pair in meta.split(':') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "t" => kind = Some(v),
            "x" => x = v.parse::<u32>().ok(),
            "y" => y = v.parse::<u32>().ok(),
            "o" => o = v.parse::<u32>().ok(),
            _ => {}
        }
    }
    match kind? {
        "a" => {
            if o == Some(0) || payload.trim().is_empty() {
                return Some(DndCommand::Unregister);
            }
            let mimes: Vec<String> = payload
                .split_ascii_whitespace()
                .filter(|mime| {
                    !mime.is_empty()
                        && mime.len() <= MAX_DND_MIME_BYTES
                        && mime.bytes().all(|b| (0x21..=0x7e).contains(&b))
                })
                .take(MAX_DND_MIMES)
                .map(str::to_owned)
                .collect();
            if mimes.is_empty() {
                Some(DndCommand::Unregister)
            } else {
                Some(DndCommand::Register(mimes))
            }
        }
        "r" => Some(DndCommand::Request(TerminalDndRequest {
            pane_id: String::new(),
            mime_index: x.unwrap_or(0),
            uri_index: y.unwrap_or(0),
            finish_op: o,
        })),
        _ => None,
    }
}
