use std::collections::VecDeque;

use corvid_protocol::execution_context::{
    ContextCommand, MAX_EXECUTION_CONTEXT_DEPTH, parse_osc3008,
};
use corvid_protocol::wire::{ExecutionContext, ExecutionContextEntry};

const FRAME_LIMIT: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct ContextStack {
    tail: VecDeque<u8>,
    awaiting_st: Option<ContextCommand>,
    entries: Vec<ExecutionContextEntry>,
}

impl ContextStack {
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
                self.entries.clear();
            }
            None => {}
        }
    }

    pub(super) fn from_snapshot(context: Option<ExecutionContext>) -> Self {
        let entries = context
            .map(|ctx| {
                ctx.entries
                    .into_iter()
                    .take(MAX_EXECUTION_CONTEXT_DEPTH)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            entries,
            ..Default::default()
        }
    }

    pub(super) fn snapshot(&self) -> Option<ExecutionContext> {
        (!self.entries.is_empty()).then(|| ExecutionContext {
            entries: self.entries.clone(),
        })
    }

    fn decode(&mut self) -> Option<(ContextCommand, bool)> {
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
        Some((parse_osc3008(raw)?, complete))
    }

    fn apply(&mut self, command: ContextCommand) {
        match command {
            ContextCommand::Start(entry) => {
                if let Some(index) = self.entries.iter().position(|item| item.id == entry.id) {
                    self.entries[index] = entry;
                    self.entries.truncate(index + 1);
                    return;
                }
                if self.entries.len() >= MAX_EXECUTION_CONTEXT_DEPTH {
                    self.entries.remove(0);
                }
                self.entries.push(entry);
            }
            ContextCommand::End { id } => {
                if let Some(index) = self.entries.iter().rposition(|item| item.id == id) {
                    self.entries.truncate(index);
                }
            }
        }
    }
}
