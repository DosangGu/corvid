use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::deck_core::model::{Completion, DeckRunKey, Snapshot};

pub const ACTION_TIMEOUT: Duration = Duration::from_secs(8);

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

    pub fn next_expiry(&self) -> Option<Instant> {
        self.pending.as_ref()?;
        self.pending_since.map(|since| since + ACTION_TIMEOUT)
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
                .is_some_and(|time| time.elapsed() > ACTION_TIMEOUT)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_expiry_tracks_pending_action_only() {
        let mut actions = Actions::default();
        assert_eq!(actions.next_expiry(), None);

        actions.send(|_| true);
        let expiry = actions.next_expiry().expect("pending expiry");
        assert!(expiry > Instant::now());

        let id = actions.pending.unwrap();
        actions.complete(Completion {
            id,
            message: "ok".into(),
            failed: false,
        });
        assert_eq!(actions.next_expiry(), None);
    }
}
