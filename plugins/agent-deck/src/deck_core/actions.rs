use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::deck_core::model::{Completion, DeckRunKey, Snapshot};

#[derive(Clone)]
pub struct FocusAction(pub Arc<Snapshot>, pub DeckRunKey);

#[derive(Default)]
pub struct Actions {
    pending: Option<Uuid>,
    pending_since: Option<Instant>,
    notice: Option<Completion>,
}

impl Actions {
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn notice(&self) -> Option<&Completion> {
        self.notice.as_ref()
    }

    pub fn complete(&mut self, completion: Completion) {
        if self.pending == Some(completion.id) {
            self.pending = None;
            self.notice = Some(completion);
        }
    }

    pub fn expire(&mut self) {
        if self.pending.is_some()
            && self
                .pending_since
                .is_some_and(|time| time.elapsed() > Duration::from_secs(8))
        {
            let id = self.pending.take().unwrap();
            self.notice = Some(Completion {
                id,
                message:
                    "The action was not confirmed. Review the current state before trying again."
                        .into(),
                failed: true,
            });
        }
    }

    pub fn send(&mut self, send: impl FnOnce(Uuid) -> bool) {
        if self.is_pending() {
            return;
        }
        let id = Uuid::new_v4();
        if send(id) {
            self.pending = Some(id);
            self.pending_since = Some(Instant::now());
            self.notice = None;
        } else {
            self.notice = Some(Completion {
                id,
                message: "Could not send the action. Wait for Corvid and try again.".into(),
                failed: true,
            });
        }
    }
}
