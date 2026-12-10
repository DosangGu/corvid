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
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        let osc = matches!(event, Some(Event::Osc));
        let (prefix, suffix) = self.framer.advance(bytes, osc, |body| {
            let raw = std::str::from_utf8(body).ok()?;
            parse_osc3008(raw)
        });
        if let Some(cmd) = prefix {
            self.apply(cmd);
        }
        if let Some(cmd) = suffix {
            self.apply(cmd);
        }
        if matches!(event, Some(Event::Reset)) {
            self.framer.reset();
            self.entries.clear();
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
