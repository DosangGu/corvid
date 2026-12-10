use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use corvid_core::agent::{
    AgentRun, Badge, Collection, Confidence, Evidence, Lifecycle, OscPhase, ProcessLiveness,
    Provider, ProviderId, RunIdentity, Source,
};
use corvid_core::layout::Location;
use corvid_protocol::wire::{
    AgentBadge, AgentCollection, AgentInfo, AgentProcessState, ProgramPhase, ProgramStatus,
    ProgramWaitKind, TerminalNotification, TerminalNotificationAction,
};
use uuid::Uuid;

use crate::projection;
use crate::provider_registry::ProviderRegistry;
use crate::publication::{Group, Projection};

const RETAINED_OSC_RUNS: usize = 64;

#[derive(Default)]
pub(crate) struct OscAgents {
    providers: ProviderRegistry,
    states: BTreeMap<Uuid, OscTerminalState>,
    runs: BTreeMap<Uuid, OscRun>,
    retired: VecDeque<Uuid>,
    dirty: BTreeSet<Uuid>,
}

#[derive(Default)]
struct OscTerminalState {
    last_phase: Option<OscPhase>,
    last_wait_kind: ProgramWaitKind,
    uses_osc_7501: bool,
    transient_attention_id: Option<Uuid>,
    active_notification_id: Option<String>,
}

struct OscRun {
    run: AgentRun,
    provider_id: Option<ProviderId>,
    location: Location,
    terminal_available: bool,
}

impl OscRun {
    fn info(&self) -> AgentInfo {
        let (process, exit_code) = projection::process(self.run.process.value);
        let (badge, pending_requests) = wire_badge(self.run.badge());
        let collection = match self.run.collection.value {
            Collection::Healthy => AgentCollection::Healthy,
            Collection::NotRegistered => AgentCollection::NotRegistered,
            Collection::Degraded => AgentCollection::Degraded,
            Collection::GapDetected => AgentCollection::GapDetected,
            Collection::Unsupported => AgentCollection::Unsupported,
        };
        AgentInfo {
            agent_run_id: self.run.identity.id.to_string(),
            terminal_id: self.run.identity.terminal_id.to_string(),
            location: Some(projection::selection(self.location)),
            provider: projection::provider(self.run.identity.provider) as i32,
            process: process as i32,
            process_identity: None,
            process_observed_unix_ms: self.run.process.evidence.observed_unix_ms,
            exit_code,
            badge: badge as i32,
            pending_requests,
            terminal_available: self.terminal_available && process == AgentProcessState::Running,
            provider_session_id: self.run.identity.provider_session.clone(),
            collection: collection as i32,
            unverified_requests: 0,
            resolved_requests: 0,
            response_observed_unix_ms: self
                .run
                .recent_response
                .as_ref()
                .map(|response| response.evidence.observed_unix_ms),
            end_reason: projection::end_reason(self.run.lifecycle.value) as i32,
            prompt_observation: projection::prompt_observation(&self.run),
            prompt_observed_unix_ms: self
                .run
                .prompt_observation
                .as_ref()
                .map(|observation| observation.evidence.observed_unix_ms),
            qualified_provider_version: None,
            cancelled_requests: 0,
            adapter: None,
            parent_run_id: None,
            actor_id: None,
            child_coverage_gap: false,
            provider_id: self
                .provider_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
                .or_else(|| {
                    (self.run.identity.provider != Provider::Terminal).then(|| {
                        ProviderId::from_provider(self.run.identity.provider)
                            .as_str()
                            .to_owned()
                    })
                }),
        }
    }
}

impl OscAgents {
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn with_providers(providers: ProviderRegistry) -> Self {
        Self {
            providers,
            ..Self::default()
        }
    }

    pub(crate) fn record_program_status(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        status: Option<&ProgramStatus>,
    ) {
        let Some(status) = status else {
            self.clear_status(terminal_id, None);
            return;
        };
        let Some(phase) = to_osc_phase(status.phase) else {
            return;
        };
        let evidence = osc_evidence();
        let state = self.states.entry(terminal_id).or_default();
        state.uses_osc_7501 |= status.osc_7501;

        let (detected_provider, detected_provider_id) = self.providers.resolve_osc_app(&status.app);
        let run = self.runs.entry(terminal_id).or_insert_with(|| OscRun {
            run: AgentRun::new_osc(
                RunIdentity {
                    id: terminal_id,
                    terminal_id,
                    launch_association: terminal_id,
                    provider: detected_provider,
                    provider_session: None,
                    parent_run_id: None,
                    actor: None,
                },
                evidence.clone(),
            ),
            provider_id: detected_provider_id.clone(),
            location,
            terminal_available: true,
        });
        run.location = location;
        run.terminal_available = true;
        if !status.app.trim().is_empty()
            && (detected_provider != Provider::Terminal
                || run.run.identity.provider == Provider::Terminal)
        {
            run.run.identity.provider = detected_provider;
            if detected_provider_id.is_some() {
                run.provider_id = detected_provider_id;
            }
        }
        Self::apply_phase_to_run(state, &mut run.run, phase, status, evidence);
        self.dirty.insert(terminal_id);
    }

    fn apply_phase_to_run(
        state: &mut OscTerminalState,
        run: &mut AgentRun,
        phase: OscPhase,
        status: &ProgramStatus,
        evidence: Evidence,
    ) {
        let wait_kind = ProgramWaitKind::try_from(status.wait_kind).unwrap_or_default();
        let emit_attention = match phase {
            OscPhase::Blocked => {
                state.last_phase != Some(OscPhase::Blocked) || state.last_wait_kind != wait_kind
            }
            OscPhase::Done => matches!(
                state.last_phase,
                Some(OscPhase::Working | OscPhase::Blocked)
            ),
            OscPhase::Error => state.last_phase != Some(OscPhase::Error),
            OscPhase::Working | OscPhase::Idle => false,
        };
        if phase == OscPhase::Working
            && let Some(att_id) = state.transient_attention_id.take()
        {
            run.acknowledge(att_id, evidence.observed_unix_ms);
            state.active_notification_id = None;
        }
        run.observe_osc_status(phase, emit_attention, evidence);
        state.last_phase = Some(phase);
        state.last_wait_kind = wait_kind;
    }

    fn clear_status(&mut self, terminal_id: Uuid, existing_run: Option<&mut AgentRun>) -> bool {
        let Some(state) = self.states.get_mut(&terminal_id) else {
            return false;
        };
        state.last_phase = None;
        state.last_wait_kind = ProgramWaitKind::Unspecified;
        state.uses_osc_7501 = false;
        if let Some(run) = existing_run {
            run.observe_osc_status(OscPhase::Idle, false, osc_evidence());
            return true;
        }
        if let Some(run) = self.runs.get_mut(&terminal_id) {
            run.run
                .observe_osc_status(OscPhase::Idle, false, osc_evidence());
            self.dirty.insert(terminal_id);
            return true;
        }
        false
    }

    pub(crate) fn record_terminal_notifications(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        notifications: &[TerminalNotification],
        existing_run: Option<&mut AgentRun>,
        healthy_hook_owner: bool,
    ) -> bool {
        let mut changed = false;
        let mut run_ref = existing_run;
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
                        let now = unix_ms();
                        if let Some(run) = run_ref.as_deref_mut() {
                            changed |= run.clear_osc_notification(att_id, now);
                        } else if let Some(run) = self.runs.get_mut(&terminal_id) {
                            changed |= run.run.clear_osc_notification(att_id, now);
                            self.dirty.insert(terminal_id);
                        }
                    }
                }
                Ok(TerminalNotificationAction::Show) => {
                    if healthy_hook_owner
                        || self
                            .states
                            .get(&terminal_id)
                            .is_some_and(|state| state.uses_osc_7501)
                    {
                        continue;
                    }
                    let evidence = osc_evidence();
                    let att_id = if let Some(run) = run_ref.as_deref_mut() {
                        run.observe_osc_notification(evidence)
                    } else {
                        let osc_run = self.runs.entry(terminal_id).or_insert_with(|| OscRun {
                            run: AgentRun::new_osc(
                                RunIdentity {
                                    id: terminal_id,
                                    terminal_id,
                                    launch_association: terminal_id,
                                    provider: Provider::Terminal,
                                    provider_session: None,
                                    parent_run_id: None,
                                    actor: None,
                                },
                                evidence.clone(),
                            ),
                            provider_id: None,
                            location,
                            terminal_available: true,
                        });
                        osc_run.location = location;
                        osc_run.terminal_available = true;
                        self.dirty.insert(terminal_id);
                        osc_run.run.observe_osc_notification(evidence)
                    };
                    let state = self.states.entry(terminal_id).or_default();
                    state.transient_attention_id = Some(att_id);
                    state.active_notification_id =
                        (!notification.id.is_empty()).then(|| notification.id.clone());
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    pub(crate) fn record_terminal_input(
        &mut self,
        terminal_id: Uuid,
        existing_run: Option<&mut AgentRun>,
    ) -> bool {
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
        let now = unix_ms();
        if let Some(run) = existing_run {
            return run.clear_osc_notification(att_id, now);
        }
        if let Some(run) = self.runs.get_mut(&terminal_id) {
            let cleared = run.run.clear_osc_notification(att_id, now);
            if cleared {
                self.dirty.insert(terminal_id);
            }
            return cleared;
        }
        false
    }

    pub(crate) fn retire_terminal(
        &mut self,
        terminal_id: Uuid,
        epoch: Uuid,
    ) -> Option<crate::history::RunRecord> {
        self.states.remove(&terminal_id);
        let run = self.runs.get_mut(&terminal_id)?;
        if !run.terminal_available && matches!(run.run.lifecycle.value, Lifecycle::Ended(_)) {
            return None;
        }
        run.terminal_available = false;
        run.run.retire_osc(osc_evidence());
        let record = crate::history::RunRecord::capture(epoch, &run.run, run.location);
        self.dirty.insert(terminal_id);
        if !self.retired.contains(&terminal_id) {
            self.retired.push_back(terminal_id);
            if self.retired.len() > RETAINED_OSC_RUNS
                && let Some(oldest) = self.retired.pop_front()
            {
                self.runs.remove(&oldest);
                self.dirty.insert(oldest);
            }
        }
        Some(record)
    }

    pub(crate) fn providers(&self) -> &ProviderRegistry {
        &self.providers
    }

    pub(crate) fn provider_id_for_terminal(&self, terminal_id: Uuid) -> Option<ProviderId> {
        let run = self.runs.get(&terminal_id)?;
        run.provider_id
            .clone()
            .filter(|id| id.as_str() != ProviderId::TERMINAL)
            .or_else(|| {
                (run.run.identity.provider != Provider::Terminal)
                    .then(|| ProviderId::from_provider(run.run.identity.provider))
            })
    }

    pub(crate) fn record_session_id(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        provider_id: Option<ProviderId>,
        session_id: Option<String>,
    ) -> bool {
        match (provider_id, session_id) {
            (Some(provider_id), Some(session_id)) => {
                let known = provider_id
                    .into_known_provider()
                    .unwrap_or(Provider::Terminal);
                let evidence = osc_evidence();
                let run = self.runs.entry(terminal_id).or_insert_with(|| OscRun {
                    run: AgentRun::new_osc(
                        RunIdentity {
                            id: terminal_id,
                            terminal_id,
                            launch_association: terminal_id,
                            provider: known,
                            provider_session: None,
                            parent_run_id: None,
                            actor: None,
                        },
                        evidence,
                    ),
                    provider_id: Some(provider_id.clone()),
                    location,
                    terminal_available: true,
                });
                let mut changed = false;
                if run.location != location {
                    run.location = location;
                    changed = true;
                }
                if run.run.identity.provider_session.as_deref() != Some(session_id.as_str()) {
                    run.run.identity.provider_session = Some(session_id);
                    changed = true;
                }
                if run.provider_id.as_ref() != Some(&provider_id) {
                    run.provider_id = Some(provider_id);
                    run.run.identity.provider = known;
                    changed = true;
                }
                if changed {
                    self.dirty.insert(terminal_id);
                }
                changed
            }
            _ => {
                let Some(run) = self.runs.get_mut(&terminal_id) else {
                    return false;
                };
                if run.run.identity.provider_session.take().is_some() {
                    self.dirty.insert(terminal_id);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn take_projections(&mut self) -> impl Iterator<Item = Projection> + '_ {
        std::mem::take(&mut self.dirty).into_iter().map(|id| {
            let entries = self.runs.get(&id).map_or_else(Vec::new, |record| {
                projection::agent(&record.run, record.info())
            });
            (Group::Agent(id), entries)
        })
    }

    pub(crate) fn inventory(&self) -> impl Iterator<Item = AgentInfo> + '_ {
        self.runs.values().map(OscRun::info)
    }

    pub(crate) fn pending_input_panes(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.runs
            .values()
            .filter(|record| {
                record.terminal_available && matches!(record.run.badge(), Badge::NeedsInput(_))
            })
            .map(|record| record.location.pane)
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn acknowledge(&mut self, run_id: Uuid, attention_id: Uuid) -> Option<u64> {
        let record = self.runs.get_mut(&run_id)?;
        if record.run.acknowledge(attention_id, unix_ms()) {
            self.dirty.insert(run_id);
            if let Some(state) = self.states.get_mut(&run_id)
                && state.transient_attention_id == Some(attention_id)
            {
                state.transient_attention_id = None;
                state.active_notification_id = None;
            }
        }
        record
            .run
            .attention
            .get(&attention_id)?
            .acknowledged_unix_ms
    }

    pub(crate) fn focus_terminal(&self, run_id: Uuid) -> Option<Uuid> {
        let record = self.runs.get(&run_id)?;
        (record.terminal_available
            && !matches!(record.run.lifecycle.value, Lifecycle::Ended(_))
            && record.run.process.value == ProcessLiveness::Running)
            .then_some(record.run.identity.terminal_id)
    }

    pub(crate) fn relocate_terminal(&mut self, terminal_id: Uuid, location: Location) {
        if let Some(record) = self.runs.get_mut(&terminal_id) {
            record.location = location;
            self.dirty.insert(terminal_id);
        }
    }
}

fn to_osc_phase(raw: i32) -> Option<OscPhase> {
    match ProgramPhase::try_from(raw).ok()? {
        ProgramPhase::Idle => Some(OscPhase::Idle),
        ProgramPhase::Working => Some(OscPhase::Working),
        ProgramPhase::Blocked => Some(OscPhase::Blocked),
        ProgramPhase::Done => Some(OscPhase::Done),
        ProgramPhase::Error => Some(OscPhase::Error),
        ProgramPhase::Unspecified => None,
    }
}

fn wire_badge(badge: Badge) -> (AgentBadge, u32) {
    let badge = match badge {
        Badge::NeedsInput(count) => return (AgentBadge::NeedsInput, count as u32),
        Badge::Unknown => AgentBadge::Unknown,
        Badge::Ended => AgentBadge::Ended,
        Badge::Working => AgentBadge::Working,
        Badge::Ready => AgentBadge::Ready,
        Badge::ResponseObserved => AgentBadge::ResponseObserved,
        Badge::Interrupted => AgentBadge::Interrupted,
        Badge::Error => AgentBadge::Error,
    };
    (badge, 0)
}

fn osc_evidence() -> Evidence {
    Evidence {
        source: Source::TerminalOsc,
        source_version: env!("CARGO_PKG_VERSION").to_owned(),
        observed_unix_ms: unix_ms(),
        provider_unix_ms: None,
        provider_event_id: None,
        confidence: Confidence::Confirmed,
        uncertainty: None,
        coverage_generation: 0,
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
    use corvid_core::agent::AttentionCause;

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
    fn osc_7501_transitions_create_run_and_deduplicated_attention() {
        let mut osc = OscAgents::default();
        let term = Uuid::new_v4();
        let location = loc();

        osc.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        let run = &osc.runs[&term].run;
        assert_eq!(run.identity.provider, Provider::Claude);
        assert_eq!(run.badge(), Badge::Working);
        assert!(run.attention.is_empty());

        // Repeated Blocked(Permission) only emits one attention; Question emits a second.
        let blocked_perm = status(
            ProgramPhase::Blocked,
            ProgramWaitKind::Permission,
            "claude",
            true,
        );
        osc.record_program_status(term, location, Some(&blocked_perm));
        osc.record_program_status(term, location, Some(&blocked_perm));
        assert_eq!(osc.runs[&term].run.badge(), Badge::NeedsInput(1));
        assert_eq!(osc.runs[&term].run.attention.len(), 1);
        assert_eq!(
            osc.runs[&term].run.attention.values().next().unwrap().cause,
            AttentionCause::Input
        );

        let blocked_question = status(
            ProgramPhase::Blocked,
            ProgramWaitKind::Question,
            "claude",
            true,
        );
        osc.record_program_status(term, location, Some(&blocked_question));
        assert_eq!(osc.runs[&term].run.attention.len(), 2);

        // Working -> Done emits Response attention; Error emits Failure attention.
        osc.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        osc.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Done,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        assert_eq!(osc.runs[&term].run.badge(), Badge::ResponseObserved);
        assert_eq!(osc.runs[&term].run.attention.len(), 3);
        assert_eq!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .filter(|item| item.cause == AttentionCause::Response)
                .count(),
            1
        );

        osc.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Error,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        assert_eq!(osc.runs[&term].run.badge(), Badge::Error);
        assert_eq!(osc.runs[&term].run.attention.len(), 4);
    }

    #[test]
    fn osc_9_creates_transient_attention_and_clears_on_input_or_close() {
        let mut osc = OscAgents::default();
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
        assert!(osc.record_terminal_notifications(
            term,
            location,
            std::slice::from_ref(&show),
            None,
            false
        ));
        assert_eq!(osc.runs[&term].run.identity.provider, Provider::Terminal);
        assert_eq!(osc.runs[&term].run.badge(), Badge::ResponseObserved);
        assert_eq!(osc.runs[&term].run.attention.len(), 1);
        assert!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .next()
                .unwrap()
                .acknowledged_unix_ms
                .is_none()
        );

        // Input clears transient notification and stale response badge when OSC 7501 is inactive.
        assert!(osc.record_terminal_input(term, None));
        assert_eq!(osc.runs[&term].run.badge(), Badge::Ready);
        assert!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .next()
                .unwrap()
                .acknowledged_unix_ms
                .is_some()
        );

        // Show again and close via OSC 99 Close.
        assert!(osc.record_terminal_notifications(term, location, &[show], None, false));
        assert_eq!(osc.runs[&term].run.badge(), Badge::ResponseObserved);
        let close = TerminalNotification {
            route_token: None,
            terminal_id: term.to_string(),
            id: "n1".to_owned(),
            title: String::new(),
            body: String::new(),
            action: TerminalNotificationAction::Close as i32,
        };
        assert!(osc.record_terminal_notifications(term, location, &[close], None, false));
        assert_eq!(osc.runs[&term].run.badge(), Badge::Ready);
        assert!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .all(|item| item.acknowledged_unix_ms.is_some())
        );
    }

    #[test]
    fn osc_9_is_suppressed_when_osc_7501_is_active() {
        let mut osc = OscAgents::default();
        let term = Uuid::new_v4();
        let location = loc();

        osc.record_program_status(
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
        assert!(!osc.record_terminal_notifications(term, location, &[show], None, false));
        assert!(osc.runs[&term].run.attention.is_empty());
    }

    #[test]
    fn focus_acknowledge_and_retire_work_for_osc_runs() {
        let mut osc = OscAgents::default();
        let term = Uuid::new_v4();
        let location = loc();

        osc.record_program_status(
            term,
            location,
            Some(&status(
                ProgramPhase::Blocked,
                ProgramWaitKind::Permission,
                "custom-tool",
                true,
            )),
        );
        assert_eq!(osc.focus_terminal(term), Some(term));
        let att_id = *osc.runs[&term].run.attention.keys().next().unwrap();
        assert!(osc.acknowledge(term, att_id).is_some());

        assert!(osc.retire_terminal(term, Uuid::new_v4()).is_some());
        assert_eq!(osc.focus_terminal(term), None);
        assert_eq!(osc.runs[&term].run.badge(), Badge::Ended);
    }

    #[test]
    fn rapid_transition_sequence_preserves_done_and_repeat_blocked_attention() {
        let mut osc = OscAgents::default();
        let term = Uuid::new_v4();
        let location = loc();

        // Idle -> Working -> Done in one batch emits Response attention.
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
            osc.record_program_status(term, location, Some(&item));
        }
        assert_eq!(osc.runs[&term].run.badge(), Badge::ResponseObserved);
        assert_eq!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .filter(|item| item.cause == AttentionCause::Response)
                .count(),
            1
        );

        // Blocked -> Working -> Blocked in one batch emits two Input attention records.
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
            osc.record_program_status(term, location, Some(&item));
        }
        assert_eq!(osc.runs[&term].run.badge(), Badge::NeedsInput(1));
        assert_eq!(
            osc.runs[&term]
                .run
                .attention
                .values()
                .filter(|item| item.cause == AttentionCause::Input)
                .count(),
            2
        );
    }

    #[test]
    fn osc_7501_preserves_custom_and_builtin_provider_ids() {
        let mut osc = OscAgents::default();
        let location = Location {
            workspace: Uuid::new_v4(),
            tab: Uuid::new_v4(),
            pane: Uuid::new_v4(),
        };
        let custom_term = Uuid::new_v4();
        osc.record_program_status(
            custom_term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "aider",
                true,
            )),
        );
        let custom_info = osc.runs[&custom_term].info();
        assert_eq!(
            custom_info.provider,
            corvid_protocol::wire::AgentProvider::Terminal as i32
        );
        assert_eq!(custom_info.provider_id.as_deref(), Some("aider"));

        let claude_term = Uuid::new_v4();
        osc.record_program_status(
            claude_term,
            location,
            Some(&status(
                ProgramPhase::Working,
                ProgramWaitKind::Unspecified,
                "claude",
                true,
            )),
        );
        let claude_info = osc.runs[&claude_term].info();
        assert_eq!(
            claude_info.provider,
            corvid_protocol::wire::AgentProvider::Claude as i32
        );
        assert_eq!(claude_info.provider_id.as_deref(), Some("claude"));
    }
}
