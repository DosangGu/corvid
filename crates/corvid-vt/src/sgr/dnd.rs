use std::collections::VecDeque;

use corvid_protocol::dnd::{MAX_DND_MIME_BYTES, MAX_DND_MIMES};
use corvid_protocol::wire::TerminalDndRequest;

const FRAME_LIMIT: usize = 4096;
const MAX_PENDING_REQUESTS: usize = 16;
const MAX_CHUNK_BUFFER_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct DndState {
    tail: VecDeque<u8>,
    awaiting_st: Option<Osc72Frame>,
    chunk_meta: Option<String>,
    chunk_payload: String,
    accept_mimes: Vec<String>,
    machine_id: Option<String>,
    last_offer_op: Option<u32>,
    pending_requests: Vec<TerminalDndRequest>,
}

struct Osc72Frame {
    meta: String,
    payload: String,
    more: bool,
}

enum DndCommand {
    Register(Vec<String>),
    Unregister,
    SetMachineId(String),
    Offer(u32),
    Request(TerminalDndRequest),
}

impl DndState {
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(frame) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            self.apply_frame(frame);
        }

        let bytes = &bytes[bytes.len().saturating_sub(FRAME_LIMIT)..];
        let excess = (self.tail.len() + bytes.len()).saturating_sub(FRAME_LIMIT);
        self.tail.drain(..excess);
        self.tail.extend(bytes);

        match event {
            Some(Event::Osc) => {
                let Some((frame, complete)) = self.decode() else {
                    return;
                };
                if complete {
                    self.apply_frame(frame);
                } else {
                    self.awaiting_st = Some(frame);
                }
            }
            Some(Event::Reset) => {
                self.awaiting_st = None;
                self.chunk_meta = None;
                self.chunk_payload.clear();
                self.accept_mimes.clear();
                self.machine_id = None;
                self.last_offer_op = None;
                self.pending_requests.clear();
            }
            None => {}
        }
    }

    pub(super) fn from_accept_mimes(accept_mimes: Vec<String>) -> Self {
        Self {
            accept_mimes: accept_mimes.into_iter().take(MAX_DND_MIMES).collect(),
            ..Default::default()
        }
    }

    pub(super) fn accept_mimes(&self) -> Vec<String> {
        self.accept_mimes.clone()
    }

    pub(super) fn take_requests(&mut self) -> Vec<TerminalDndRequest> {
        std::mem::take(&mut self.pending_requests)
    }

    fn decode(&mut self) -> Option<(Osc72Frame, bool)> {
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
        let rest = raw.strip_prefix("72;")?;
        let (meta, payload) = rest.split_once(';').unwrap_or((rest, ""));
        let more = meta.split(':').any(|pair| pair == "m=1");
        Some((
            Osc72Frame {
                meta: meta.to_owned(),
                payload: payload.to_owned(),
                more,
            },
            complete,
        ))
    }

    fn apply_frame(&mut self, frame: Osc72Frame) {
        if frame.more {
            if self.chunk_meta.is_none() {
                self.chunk_meta = Some(frame.meta);
            }
            if self.chunk_payload.len() + frame.payload.len() > MAX_CHUNK_BUFFER_BYTES {
                self.chunk_meta = None;
                self.chunk_payload.clear();
                return;
            }
            self.chunk_payload.push_str(&frame.payload);
            return;
        }
        let (meta, payload_owned);
        let payload = if let Some(first_meta) = self.chunk_meta.take() {
            if self.chunk_payload.len() + frame.payload.len() > MAX_CHUNK_BUFFER_BYTES {
                self.chunk_payload.clear();
                return;
            }
            self.chunk_payload.push_str(&frame.payload);
            meta = first_meta;
            payload_owned = std::mem::take(&mut self.chunk_payload);
            payload_owned.as_str()
        } else {
            meta = frame.meta;
            frame.payload.as_str()
        };
        if let Some(command) = parse_osc72(&meta, payload) {
            self.apply(command);
        }
    }

    fn apply(&mut self, command: DndCommand) {
        match command {
            DndCommand::Register(mimes) => self.accept_mimes = mimes,
            DndCommand::Unregister => {
                self.accept_mimes.clear();
                self.last_offer_op = None;
            }
            DndCommand::SetMachineId(id) => {
                self.machine_id = (!id.is_empty()).then_some(id);
            }
            DndCommand::Offer(op) => self.last_offer_op = Some(op),
            DndCommand::Request(request) => {
                if self.pending_requests.len() >= MAX_PENDING_REQUESTS {
                    self.pending_requests.remove(0);
                }
                self.pending_requests.push(request);
            }
        }
    }
}

fn parse_osc72(meta: &str, payload: &str) -> Option<DndCommand> {
    let mut kind: Option<&str> = None;
    let mut x: Option<u32> = None;
    let mut y: Option<u32> = None;
    let mut dir_handle: Option<u32> = None;
    let mut o: Option<u32> = None;
    for pair in meta.split(':') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "t" => kind = Some(v),
            "x" => x = v.parse::<u32>().ok(),
            "y" => y = v.parse::<u32>().ok(),
            "Y" => dir_handle = v.parse::<u32>().ok(),
            "o" => o = v.parse::<u32>().ok(),
            _ => {}
        }
    }
    match kind? {
        "A" => Some(DndCommand::Unregister),
        "a" => {
            if x == Some(1) {
                return Some(DndCommand::SetMachineId(payload.trim().to_owned()));
            }
            if o == Some(0) {
                return Some(DndCommand::Unregister);
            }
            if payload.trim().is_empty() {
                return Some(DndCommand::Register(vec!["*/*".to_owned()]));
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
                None
            } else {
                Some(DndCommand::Register(mimes))
            }
        }
        "o" => Some(DndCommand::Offer(o.unwrap_or(0))),
        "r" => Some(DndCommand::Request(TerminalDndRequest {
            pane_id: String::new(),
            mime_index: x.unwrap_or(0),
            uri_index: y.unwrap_or(0),
            finish_op: o,
            dir_handle,
        })),
        _ => None,
    }
}
