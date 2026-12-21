use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use corvid_core::attention::{Attention, AttentionCause, normalize_app_id};
use corvid_core::layout::Location;
use corvid_protocol::wire::{
    ProgramPhase, ProgramStatus, ProgramWaitKind, TerminalNotification, TerminalNotificationAction,
};
use uuid::Uuid;

const MAX_ATTENTION: usize = 256;
const TERMINAL_APP: &str = "terminal";

#[derive(Default)]
pub(crate) struct TerminalAttentionTracker {
    states: BTreeMap<Uuid, TerminalAttentionState>,
    dirty: BTreeSet<Uuid>,
}

struct TerminalAttentionState {
    location: Location,
    app_id: Option<String>,
    last_phase: Option<ProgramPhase>,
    last_wait_kind: ProgramWaitKind,
    uses_osc_7501: bool,
    transient_attention_id: Option<Uuid>,
    active_notification_id: Option<String>,
    program_observed_unix_ms: Option<u64>,
    response_observed_unix_ms: Option<u64>,
    response_pending: bool,
    attention: BTreeMap<Uuid, Attention>,
}

impl TerminalAttentionState {
    fn new(location: Location) -> Self {
        Self {
            location,
            app_id: None,
            last_phase: None,
            last_wait_kind: ProgramWaitKind::Unspecified,
            uses_osc_7501: false,
            transient_attention_id: None,
            active_notification_id: None,
            program_observed_unix_ms: None,
            response_observed_unix_ms: None,
            response_pending: false,
            attention: BTreeMap::new(),
        }
    }

    fn push_attention(&mut self, cause: AttentionCause, observed_unix_ms: u64) -> Uuid {
        if self.attention.len() >= MAX_ATTENTION
            && let Some(oldest) = self
                .attention
                .iter()
                .min_by_key(|(id, item)| (item.created_unix_ms, *id))
                .map(|(id, _)| *id)
        {
            self.attention.remove(&oldest);
        }
        let id = Uuid::new_v4();
        self.attention.insert(
            id,
            Attention {
                id,
                cause,
                created_unix_ms: observed_unix_ms,
                acknowledged_unix_ms: None,
            },
        );
        id
    }

    fn acknowledge(&mut self, attention_id: Uuid, unix_ms: u64) -> bool {
        let Some(attention) = self.attention.get_mut(&attention_id) else {
            return false;
        };
        if attention.acknowledged_unix_ms.is_some() {
            return false;
        }
        attention.acknowledged_unix_ms = Some(unix_ms);
        true
    }
}

impl TerminalAttentionTracker {
    pub(crate) fn record_program_status(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        status: Option<&ProgramStatus>,
    ) {
        let Some(status) = status else {
            self.clear_status(terminal_id);
            return;
        };
        let Ok(phase) = ProgramPhase::try_from(status.phase) else {
            return;
        };
        if phase == ProgramPhase::Unspecified {
            return;
        }
        let now = unix_ms();
        let state = self
            .states
            .entry(terminal_id)
            .or_insert_with(|| TerminalAttentionState::new(location));
        state.location = location;
        state.uses_osc_7501 |= status.osc_7501;
        state.program_observed_unix_ms = Some(now);

        if let Some(detected) = normalize_app_id(&status.app)
            && (detected != TERMINAL_APP
                || state.app_id.as_deref().is_none_or(|id| id == TERMINAL_APP))
        {
            state.app_id = Some(detected);
        }

        let wait_kind = ProgramWaitKind::try_from(status.wait_kind).unwrap_or_default();
        let emit_attention = match phase {
            ProgramPhase::Blocked => {
                state.last_phase != Some(ProgramPhase::Blocked) || state.last_wait_kind != wait_kind
            }
            ProgramPhase::Done => matches!(
                state.last_phase,
                Some(ProgramPhase::Working | ProgramPhase::Blocked)
            ),
            ProgramPhase::Error => state.last_phase != Some(ProgramPhase::Error),
            ProgramPhase::Working | ProgramPhase::Idle | ProgramPhase::Unspecified => false,
        };

        match phase {
            ProgramPhase::Working => {
                if let Some(att_id) = state.transient_attention_id.take() {
                    state.acknowledge(att_id, now);
                    state.active_notification_id = None;
                }
                state.response_pending = false;
            }
            ProgramPhase::Blocked => {
                state.response_pending = false;
                if emit_attention {
                    state.push_attention(AttentionCause::Input, now);
                }
            }
            ProgramPhase::Done => {
                state.response_pending = true;
                state.response_observed_unix_ms = Some(now);
                if emit_attention {
                    state.push_attention(AttentionCause::Response, now);
                }
            }
            ProgramPhase::Error => {
                state.response_pending = false;
                state.response_observed_unix_ms = Some(now);
                if emit_attention {
                    state.push_attention(AttentionCause::Failure, now);
                }
            }
            ProgramPhase::Idle => {
                state.response_pending = false;
            }
            ProgramPhase::Unspecified => {}
        }

        state.last_phase = Some(phase);
        state.last_wait_kind = wait_kind;
        self.dirty.insert(terminal_id);
    }

    fn clear_status(&mut self, terminal_id: Uuid) -> bool {
        let Some(state) = self.states.get_mut(&terminal_id) else {
            return false;
        };
        state.last_phase = None;
        state.last_wait_kind = ProgramWaitKind::Unspecified;
        state.uses_osc_7501 = false;
        state.response_pending = false;
        self.dirty.insert(terminal_id);
        true
    }

    pub(crate) fn record_terminal_notifications(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        notifications: &[TerminalNotification],
    ) -> bool {
        let mut changed = false;
        for notification in notifications {
            match TerminalNotificationAction::try_from(notification.action) {
                Ok(TerminalNotificationAction::Close) => {
                    let Some(state) = self.states.get_mut(&terminal_id) else {
                        continue;
                    };
                    let matches_id = notification.id.is_empty()
                        || state
                            .active_notification_id
                            .as_deref()
                            .is_none_or(|id| id == notification.id);
                    if matches_id && let Some(att_id) = state.transient_attention_id.take() {
                        state.active_notification_id = None;
                        let acked = state.acknowledge(att_id, unix_ms());
                        let cleared_response =
                            std::mem::replace(&mut state.response_pending, false);
                        if acked || cleared_response {
                            changed = true;
                            self.dirty.insert(terminal_id);
                        }
                    }
                }
                Ok(TerminalNotificationAction::Show) => {
                    if self
                        .states
                        .get(&terminal_id)
                        .is_some_and(|state| state.uses_osc_7501)
                    {
                        continue;
                    }
                    let now = unix_ms();
                    let state = self
                        .states
                        .entry(terminal_id)
                        .or_insert_with(|| TerminalAttentionState::new(location));
                    state.location = location;
                    state.program_observed_unix_ms = Some(now);
                    state.response_observed_unix_ms = Some(now);
                    state.response_pending = true;
                    let att_id = state.push_attention(AttentionCause::Response, now);
                    state.transient_attention_id = Some(att_id);
                    state.active_notification_id =
                        (!notification.id.is_empty()).then(|| notification.id.clone());
                    self.dirty.insert(terminal_id);
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    pub(crate) fn record_terminal_input(&mut self, terminal_id: Uuid) -> bool {
        let Some(state) = self.states.get_mut(&terminal_id) else {
            return false;
        };
        if state.uses_osc_7501 {
            return false;
        }
        let Some(att_id) = state.transient_attention_id.take() else {
            return false;
        };
        state.active_notification_id = None;
        let acked = state.acknowledge(att_id, unix_ms());
        let cleared_response = std::mem::replace(&mut state.response_pending, false);
        let cleared = acked || cleared_response;
        if cleared {
            self.dirty.insert(terminal_id);
        }
        cleared
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn acknowledge(&mut self, terminal_id: Uuid, attention_id: Uuid) -> Option<u64> {
        let state = self.states.get_mut(&terminal_id)?;
        if state.acknowledge(attention_id, unix_ms()) {
            self.dirty.insert(terminal_id);
            if state.transient_attention_id == Some(attention_id) {
                state.transient_attention_id = None;
                state.active_notification_id = None;
            }
        }
        state.attention.get(&attention_id)?.acknowledged_unix_ms
    }

    pub(crate) fn relocate_terminal(&mut self, terminal_id: Uuid, location: Location) {
        if let Some(state) = self.states.get_mut(&terminal_id) {
            state.location = location;
            self.dirty.insert(terminal_id);
        }
    }

    pub(crate) fn retire_terminal(&mut self, terminal_id: Uuid) -> bool {
        self.dirty.remove(&terminal_id);
        self.states.remove(&terminal_id).is_some()
    }

    #[cfg(test)]
    pub(crate) fn pending_input_panes(&self) -> BTreeSet<Uuid> {
        self.states
            .values()
            .filter(|state| state.last_phase == Some(ProgramPhase::Blocked))
            .map(|state| state.location.pane)
            .collect()
    }

    pub(crate) fn observation(&self, terminal_id: Uuid) -> (Option<u64>, Option<u64>, bool) {
        self.states
            .get(&terminal_id)
            .map_or((None, None, false), |state| {
                (
                    state.program_observed_unix_ms,
                    state.response_observed_unix_ms,
                    state.response_pending,
                )
            })
    }

    pub(crate) fn attention_records(&self, terminal_id: Uuid) -> Vec<Attention> {
        self.states
            .get(&terminal_id)
            .map_or_else(Vec::new, |state| {
                state.attention.values().cloned().collect()
            })
    }

    pub(crate) fn take_dirty_terminals(&mut self) -> BTreeSet<Uuid> {
        std::mem::take(&mut self.dirty)
    }
}

fn unix_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::TerminalNotification;

    fn loc() -> Location {
        Location {
            workspace: Uuid::new_v4(),
            tab: Uuid::new_v4(),
            pane: Uuid::new_v4(),
        }
    }

    fn status(
        phase: ProgramPhase,
        wait_kind: ProgramWaitKind,
        app: &str,
        osc_7501: bool,
    ) -> ProgramStatus {
        ProgramStatus {
            phase: phase as i32,
            wait_kind: wait_kind as i32,
            progress: None,
            app: app.to_owned(),
            title: String::new(),
            message: String::new(),
            osc_7501,
            session_id: None,
        }
    }

    #[test]
    fn osc_7501_transitions_create_observation_and_deduplicated_attention() {
        let mut tracker = TerminalAttentionTracker::default();
        let term = Uuid::new_v4();
        let location = loc();

        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        let state = &tracker.states[&term];
        assert_eq!(state.app_id.as_deref(), Some("claude"));
        assert!(state.program_observed_unix_ms.is_some());
        assert!(!state.response_pending);
        assert!(state.attention.is_empty());

        // Repeated Blocked(Permission) only emits one attention; Question emits a second.
        let blocked_perm = status(
            ProgramPhase::Blocked,
            ProgramWaitKind::Permission,
            "claude",
            true,
        );
        tracker.record_program_status(term, location, Some(&blocked_perm));
        tracker.record_program_status(term, location, Some(&blocked_perm));
        assert!(tracker.pending_input_panes().contains(&location.pane));
        let records = tracker.attention_records(term);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].cause, AttentionCause::Input);

        let blocked_question = status(
            ProgramPhase::Blocked,
            ProgramWaitKind::Question,
            "claude",
            true,
        );
        tracker.record_program_status(term, location, Some(&blocked_question));
        assert_eq!(tracker.attention_records(term).len(), 2);

        // Working -> Done emits Response attention and sets response_pending; Error emits Failure.
        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Done,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        let (_, resp_ts, response_pending) = tracker.observation(term);
        assert!(resp_ts.is_some());
        assert!(response_pending);
        assert!(!tracker.pending_input_panes().contains(&location.pane));
        assert_eq!(tracker.attention_records(term).len(), 3);
        assert_eq!(
            tracker
                .attention_records(term)
                .iter()
                .filter(|item| item.cause == AttentionCause::Response)
                .count(),
            1
        );

        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Error,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        assert!(!tracker.observation(term).2);
        assert_eq!(tracker.attention_records(term).len(), 4);
    }

    #[test]
    fn osc_9_creates_transient_attention_and_clears_on_input_or_close() {
        let mut tracker = TerminalAttentionTracker::default();
        let term = Uuid::new_v4();
        let location = loc();

        let show = TerminalNotification {
            route_token: None,
            terminal_id: term.to_string(),
            id: "n1".to_owned(),
            title: "Build".to_owned(),
            body: "Done".to_owned(),
            action: TerminalNotificationAction::Show as i32,
        };
        assert!(tracker.record_terminal_notifications(term, location, std::slice::from_ref(&show)));
        assert_eq!(tracker.states[&term].app_id, None);
        assert!(tracker.observation(term).2);
        let records = tracker.attention_records(term);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].cause, AttentionCause::Response);
        assert!(records[0].acknowledged_unix_ms.is_none());

        // Input clears transient notification and response_pending when OSC 7501 is inactive.
        assert!(tracker.record_terminal_input(term));
        assert!(!tracker.observation(term).2);
        assert!(
            tracker.attention_records(term)[0]
                .acknowledged_unix_ms
                .is_some()
        );

        // Show again and close via OSC 99 Close.
        assert!(tracker.record_terminal_notifications(term, location, &[show]));
        assert!(tracker.observation(term).2);
        let close = TerminalNotification {
            route_token: None,
            terminal_id: term.to_string(),
            id: "n1".to_owned(),
            title: String::new(),
            body: String::new(),
            action: TerminalNotificationAction::Close as i32,
        };
        assert!(tracker.record_terminal_notifications(term, location, &[close]));
        assert!(!tracker.observation(term).2);
        assert!(
            tracker
                .attention_records(term)
                .iter()
                .all(|item| item.acknowledged_unix_ms.is_some())
        );
    }

    #[test]
    fn osc_9_is_suppressed_when_osc_7501_is_active() {
        let mut tracker = TerminalAttentionTracker::default();
        let term = Uuid::new_v4();
        let location = loc();

        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "codex",
                true,
            )),
        );
        let show = TerminalNotification {
            route_token: None,
            terminal_id: term.to_string(),
            id: String::new(),
            title: "Codex".to_owned(),
            body: "Done".to_owned(),
            action: TerminalNotificationAction::Show as i32,
        };
        assert!(!tracker.record_terminal_notifications(term, location, &[show]));
        assert!(tracker.attention_records(term).is_empty());
    }

    #[test]
    fn acknowledge_and_retire_work_for_tracked_terminals() {
        let mut tracker = TerminalAttentionTracker::default();
        let term = Uuid::new_v4();
        let location = loc();

        tracker.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Blocked,
                ProgramWaitKind::Permission,
                "custom-tool",
                true,
            )),
        );
        let att_id = tracker.attention_records(term)[0].id;
        assert!(tracker.acknowledge(term, att_id).is_some());
        assert!(tracker.pending_input_panes().contains(&location.pane));

        assert!(tracker.retire_terminal(term));
        assert!(!tracker.retire_terminal(term));
        assert!(tracker.pending_input_panes().is_empty());
        assert!(tracker.attention_records(term).is_empty());
        assert_eq!(tracker.observation(term), (None, None, false));
    }

    #[test]
    fn rapid_transition_sequence_preserves_done_and_repeat_blocked_attention() {
        let mut tracker = TerminalAttentionTracker::default();
        let term = Uuid::new_v4();
        let location = loc();

        for item in [
            status(
                ProgramPhase::Idle,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            ),
            status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            ),
            status(
                ProgramPhase::Done,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            ),
        ] {
            tracker.record_program_status(term, location, Some(&item));
        }
        assert!(tracker.observation(term).2);
        assert_eq!(
            tracker
                .attention_records(term)
                .iter()
                .filter(|item| item.cause == AttentionCause::Response)
                .count(),
            1
        );

        for item in [
            status(
                ProgramPhase::Blocked,
                ProgramWaitKind::Permission,
                "claude",
                true,
            ),
            status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            ),
            status(
                ProgramPhase::Blocked,
                ProgramWaitKind::Permission,
                "claude",
                true,
            ),
        ] {
            tracker.record_program_status(term, location, Some(&item));
        }
        assert!(tracker.pending_input_panes().contains(&location.pane));
        assert_eq!(
            tracker
                .attention_records(term)
                .iter()
                .filter(|item| item.cause == AttentionCause::Input)
                .count(),
            2
        );
    }

    #[test]
    fn osc_7501_preserves_custom_and_builtin_app_ids() {
        let mut tracker = TerminalAttentionTracker::default();
        let location = loc();
        let custom_term = Uuid::new_v4();
        tracker.record_program_status(
            custom_term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "aider",
                true,
            )),
        );
        assert_eq!(
            tracker.states[&custom_term].app_id.as_deref(),
            Some("aider")
        );

        let claude_term = Uuid::new_v4();
        tracker.record_program_status(
            claude_term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        assert_eq!(
            tracker.states[&claude_term].app_id.as_deref(),
            Some("claude")
        );
    }
}
