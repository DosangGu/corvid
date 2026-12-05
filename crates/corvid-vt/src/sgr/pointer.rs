use std::collections::VecDeque;

use corvid_protocol::wire::PointerShape;

const FRAME_LIMIT: usize = 512;
const MAX_STACK_DEPTH: usize = 8;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct PointerStack {
    tail: VecDeque<u8>,
    awaiting_st: Option<PointerCommand>,
    stack: Vec<PointerShape>,
}

#[derive(Clone, Copy)]
enum PointerCommand {
    Set(PointerShape),
    Push(PointerShape),
    Pop,
    Reset,
}

impl PointerStack {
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
                self.stack.clear();
            }
            None => {}
        }
    }

    pub(super) fn from_current(shape: Option<PointerShape>) -> Self {
        let mut stack = Self::default();
        if let Some(shape) = shape {
            stack.stack.push(shape);
        }
        stack
    }

    pub(super) fn current(&self) -> Option<PointerShape> {
        self.stack.last().copied()
    }

    fn decode(&mut self) -> Option<(PointerCommand, bool)> {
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
        let command = parse_osc22(raw)?;
        Some((command, complete))
    }

    fn apply(&mut self, command: PointerCommand) {
        match command {
            PointerCommand::Set(shape) => {
                if let Some(top) = self.stack.last_mut() {
                    *top = shape;
                } else {
                    self.stack.push(shape);
                }
            }
            PointerCommand::Push(shape) => {
                if self.stack.len() >= MAX_STACK_DEPTH {
                    self.stack.remove(0);
                }
                self.stack.push(shape);
            }
            PointerCommand::Pop => {
                self.stack.pop();
            }
            PointerCommand::Reset => {
                self.stack.clear();
            }
        }
    }
}

fn parse_osc22(raw: &str) -> Option<PointerCommand> {
    let arg = raw.strip_prefix("22;")?.trim();
    if arg.is_empty() {
        return Some(PointerCommand::Reset);
    }
    if arg == "<" {
        return Some(PointerCommand::Pop);
    }
    if let Some(rest) = arg.strip_prefix('>') {
        return parse_shape(rest.trim()).map(PointerCommand::Push);
    }
    parse_shape(arg).map(PointerCommand::Set)
}

fn parse_shape(name: &str) -> Option<PointerShape> {
    let first = name.split(',').next()?.trim();
    match first {
        "default" | "left_ptr" => Some(PointerShape::Default),
        "text" | "xterm" => Some(PointerShape::Text),
        "pointer" | "hand" | "hand2" => Some(PointerShape::Pointer),
        "move" | "fleur" => Some(PointerShape::Move),
        "grab" => Some(PointerShape::Grab),
        "grabbing" => Some(PointerShape::Grabbing),
        "ew-resize" | "col-resize" => Some(PointerShape::EwResize),
        "ns-resize" | "row-resize" => Some(PointerShape::NsResize),
        "not-allowed" | "no-drop" => Some(PointerShape::NotAllowed),
        "wait" | "progress" | "watch" => Some(PointerShape::Wait),
        "crosshair" | "cross" => Some(PointerShape::Crosshair),
        _ => None,
    }
}
