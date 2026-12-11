use corvid_protocol::execution_context::{
    ContextCommand, MAX_EXECUTION_CONTEXT_DEPTH, parse_osc3008,
};
use corvid_protocol::wire::{ExecutionContext, ExecutionContextEntry};

use super::framer::OscFramer;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct ContextStack {
    framer: OscFramer<ContextCommand>,
    entries: Vec<ExecutionContextEntry>,
}

impl ContextStack {
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) -> bool {
        let osc = matches!(event, Some(Event::Osc));
        let (prefix, suffix) = self.framer.advance(bytes, osc, |body| {
            let raw = std::str::from_utf8(body).ok()?;
            parse_osc3008(raw)
        });
        let mut changed = false;
        if let Some(cmd) = prefix {
            changed |= self.apply(cmd);
        }
        if let Some(cmd) = suffix {
            changed |= self.apply(cmd);
        }
        if matches!(event, Some(Event::Reset)) && !self.entries.is_empty() {
            self.framer.reset();
            self.entries.clear();
            changed = true;
        } else if matches!(event, Some(Event::Reset)) {
            self.framer.reset();
        }
        changed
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

    fn apply(&mut self, command: ContextCommand) -> bool {
        match command {
            ContextCommand::Start(entry) => {
                if let Some(index) = self.entries.iter().position(|item| item.id == entry.id) {
                    if self.entries[index] == entry && self.entries.len() == index + 1 {
                        return false;
                    }
                    self.entries[index] = entry;
                    self.entries.truncate(index + 1);
                    return true;
                }
                if self.entries.len() >= MAX_EXECUTION_CONTEXT_DEPTH {
                    self.entries.remove(0);
                }
                self.entries.push(entry);
                true
            }
            ContextCommand::End { id } => {
                if let Some(index) = self.entries.iter().rposition(|item| item.id == id) {
                    self.entries.truncate(index);
                    return true;
                }
                false
            }
        }
    }
}
