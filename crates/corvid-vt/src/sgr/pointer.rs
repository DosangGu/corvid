use corvid_protocol::wire::PointerShape;

use super::framer::OscFramer;

const FRAME_LIMIT: usize = 512;
const MAX_STACK_DEPTH: usize = 8;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

pub(super) struct PointerStack {
    framer: OscFramer<PointerCommand>,
    stack: Vec<PointerShape>,
}

impl Default for PointerStack {
    fn default() -> Self {
        Self {
            framer: OscFramer::with_limit(FRAME_LIMIT),
            stack: Vec::new(),
        }
    }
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
        let osc = matches!(event, Some(Event::Osc));
        let (prefix, suffix) = self.framer.advance(bytes, osc, |body| {
            let raw = std::str::from_utf8(body).ok()?;
            parse_osc22(raw)
        });
        if let Some(cmd) = prefix {
            self.apply(cmd);
        }
        if let Some(cmd) = suffix {
            self.apply(cmd);
        }
        if matches!(event, Some(Event::Reset)) {
            self.framer.reset();
            self.stack.clear();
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
