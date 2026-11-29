use std::collections::{BTreeMap, BTreeSet, VecDeque};

use uuid::Uuid;

use super::{
    Activity, AgentRun, Attention, AttentionCause, Collection, Confidence, EndReason, Evidence,
    InputRequest, Lifecycle, Observation, ObservationKind, Observed, ProcessLiveness,
    PromptObservation, RequestKey, RequestKind, RequestStatus, Resolution, Response,
    ResponseOutcome, Source, WorkKey,
};

const MAX_SCOPES: usize = 256;
const MAX_REQUESTS: usize = 256;
const MAX_ATTENTION: usize = 256;
const MAX_RECENT_KEYS: usize = 1024;
const MAX_ORPHANS: usize = 256;
const ORPHAN_WINDOW_MS: u64 = 5_000;
const UNKEYED_PERMISSION_COALESCE_MS: u64 = 1_000;
const MAX_ID_BYTES: usize = 256;
const MAX_EVIDENCE_TEXT_BYTES: usize = 1024;

#[derive(Default)]
pub(super) struct Correlation {
    current_turn: Option<String>,
    pub(super) response_for_prompt: bool,
    generation: u64,
    gap_recovery: GapRecovery,
    deliveries: Recent<Uuid>,
    provider_events: Recent<(Source, String)>,
    tentative_turns: Recent<String>,
    displaced_prompts: Recent<String>,
    superseded_turns: Recent<String>,
    completed_turns: Recent<String>,
    response_attention_turns: Recent<String>,
    interrupted_turns: Recent<String>,
    completed_work: Recent<WorkKey>,
    finished_requests: Recent<RequestKey>,
    recovered_requests: BTreeSet<RequestKey>,
    batch_finished_inputs: Recent<RequestKey>,
    orphan_results: BTreeMap<RequestKey, OrphanResult>,
    expired_results: Recent<RequestKey>,
    last_unkeyed_permission_ms: Option<u64>,
}

#[derive(Default)]
enum GapRecovery {
    #[default]
    None,
    AwaitingPrompt,
    AwaitingTurn {
        id: String,
        submission: Evidence,
    },
}

struct OrphanResult {
    deadline_ms: u64,
    state: Observed<RequestStatus>,
}

struct Recent<T> {
    order: VecDeque<T>,
    keys: BTreeSet<T>,
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            keys: BTreeSet::new(),
        }
    }
}

impl<T: Clone + Ord> Recent<T> {
    fn insert(&mut self, key: T) -> bool {
        if !self.keys.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > MAX_RECENT_KEYS
            && let Some(oldest) = self.order.pop_front()
        {
            self.keys.remove(&oldest);
        }
        true
    }

    fn contains(&self, key: &T) -> bool {
        self.keys.contains(key)
    }
}

impl AgentRun {
    /// Last confirmed prompt still open when transferring a live process.
    pub fn current_open_turn(&self) -> Option<&str> {
        self.correlation
            .current_turn
            .as_deref()
            .filter(|turn| self.is_current_open_turn(turn))
    }

    pub fn is_current_open_turn(&self, turn: &str) -> bool {
        self.correlation
            .current_turn
            .as_ref()
            .is_some_and(|current| {
                current == turn && !self.correlation.completed_turns.contains(current)
            })
    }

    /// Restore inferred activity and prompt state across a daemon handoff without
    /// emitting attention records or marking collection healthy.
    pub fn recover_handoff_state(
        &mut self,
        activity: Option<Activity>,
        prompt_observation: Option<PromptObservation>,
        response_for_prompt: bool,
        observed_unix_ms: Option<u64>,
        evidence: &Evidence,
    ) {
        let mut inferred = evidence.clone();
        inferred.confidence = Confidence::Inferred;
        if let Some(time) = observed_unix_ms.filter(|time| *time != 0) {
            inferred.observed_unix_ms = time;
        }
        if let Some(activity) = activity.filter(|activity| *activity != Activity::Unknown) {
            self.activity = Observed::new(activity, &inferred);
        }
        if let Some(observation) = prompt_observation {
            self.prompt_observation = Some(Observed::new(observation, &inferred));
        }
        self.correlation.response_for_prompt = response_for_prompt;
    }

    /// Apply a normalized observation to this run. The caller authenticates its owner
    /// and supplies daemon receipt times. The return value signals a visible change.
    pub fn apply(&mut self, observation: Observation, monotonic_ms: u64) -> bool {
        if observation.run_id != self.identity.id || !observation.is_bounded() {
            return false;
        }

        let mut evidence = observation.evidence;
        let expired = self.tick(monotonic_ms, evidence.observed_unix_ms);
        if !self.correlation.deliveries.insert(observation.delivery_id) {
            return expired;
        }
        if let Some(event_id) = &evidence.provider_event_id
            && !self
                .correlation
                .provider_events
                .insert((evidence.source, event_id.clone()))
        {
            return expired;
        }

        evidence.coverage_generation = self.correlation.generation;
        let kind = observation.kind;
        let changed = match kind {
            ObservationKind::Process(liveness) => self.observe_process(liveness, &evidence),
            _ if matches!(self.lifecycle.value, Lifecycle::Ended(_)) => false,
            _ => self.apply_live(kind, &evidence, monotonic_ms),
        };
        expired || changed
    }

    /// Expire unmatched results using the daemon's monotonic clock.
    pub fn tick(&mut self, monotonic_ms: u64, unix_ms: u64) -> bool {
        let mut expired = false;
        let correlation = &mut self.correlation;
        correlation.orphan_results.retain(|key, result| {
            if monotonic_ms < result.deadline_ms {
                return true;
            }
            correlation.expired_results.insert(key.clone());
            expired = true;
            false
        });
        if expired {
            self.record_gap(unix_ms, "unmatched input result expired");
        }
        expired
    }

    fn apply_live(
        &mut self,
        kind: ObservationKind,
        evidence: &Evidence,
        monotonic_ms: u64,
    ) -> bool {
        match kind {
            ObservationKind::ContextObserved if evidence.confidence == Confidence::Confirmed => {
                replace(&mut self.lifecycle, Lifecycle::Live, evidence)
            }
            ObservationKind::TurnStarted(turn) => self.start_turn(turn, evidence, false),
            ObservationKind::InteractivePromptSubmitted(turn) => {
                self.start_turn(turn, evidence, true)
            }
            ObservationKind::ModelRequested(turn) => {
                self.observe_execution(turn, PromptObservation::ModelRequested, evidence)
            }
            ObservationKind::ModelAttemptFinished(turn) => {
                self.observe_execution(turn, PromptObservation::ModelAttemptFinished, evidence)
            }
            ObservationKind::ToolExecuted(key) => {
                let turn = key.turn.clone();
                let (first, closed) = self.finish_work_scope(key, evidence);
                (first
                    && turn.is_some_and(|turn| {
                        self.observe_execution(turn, PromptObservation::ToolExecuted, evidence)
                    }))
                    || closed
            }
            ObservationKind::WorkStarted(key) => self.start_work(key, evidence),
            ObservationKind::WorkFinished(key) => self.finish_work(key, evidence),
            ObservationKind::InputRequested { key, kind } => {
                self.request_input(key, kind, evidence, monotonic_ms)
            }
            ObservationKind::InputResolved { key, resolution } => {
                self.resolve_input(key, resolution, evidence, monotonic_ms)
            }
            ObservationKind::InputBatchFinished { turn, tools } => {
                self.finish_input_batch(turn, tools, evidence)
            }
            ObservationKind::Response {
                response,
                final_boundary,
            } => self.observe_response(response, final_boundary, evidence),
            ObservationKind::PromptReady if self.can_assert_wait(evidence) => {
                let had_prompt = self.prompt_observation.take().is_some();
                let had_response = std::mem::take(&mut self.correlation.response_for_prompt);
                replace(&mut self.activity, Activity::AwaitingPrompt, evidence)
                    || had_response
                    || had_prompt
            }
            ObservationKind::ContextEnded(reason)
                if evidence.confidence == Confidence::Confirmed =>
            {
                self.end(reason, evidence);
                true
            }
            ObservationKind::Collection(health) => self.observe_collection(health, evidence),
            ObservationKind::HookDeliveryGap => self.observe_hook_gap(evidence),
            _ => false,
        }
    }

    fn start_turn(&mut self, turn: String, evidence: &Evidence, recheck_input: bool) -> bool {
        if self.correlation.completed_turns.contains(&turn)
            || self.correlation.superseded_turns.contains(&turn)
            || self.active_turns.contains_key(&turn)
            || self.correlation.current_turn.as_ref() == Some(&turn)
                && self.prompt_observation.is_some()
        {
            return false;
        }
        let confirmed = evidence.confidence == Confidence::Confirmed;
        if confirmed && self.active_turns.len() == MAX_SCOPES {
            self.record_gap(evidence.observed_unix_ms, "active turn limit reached");
            return true;
        }
        if !confirmed && !self.correlation.tentative_turns.insert(turn.clone()) {
            return false;
        }
        if !matches!(self.correlation.gap_recovery, GapRecovery::None)
            && evidence.source == Source::ProviderHook
            && evidence.confidence != Confidence::Unknown
            && self.correlation.current_turn.as_ref() != Some(&turn)
        {
            self.correlation.gap_recovery = GapRecovery::AwaitingTurn {
                id: turn.clone(),
                submission: evidence.clone(),
            };
        }
        let previous = self.correlation.current_turn.replace(turn.clone());
        if let Some(previous) = previous.filter(|previous| previous != &turn) {
            self.correlation.superseded_turns.insert(previous.clone());
            if recheck_input {
                self.displace_prompt(previous, evidence);
            }
        }
        self.correlation.response_for_prompt = false;
        self.correlation.last_unkeyed_permission_ms = None;
        self.prompt_observation = (evidence.source == Source::ProviderHook
            && evidence.confidence != Confidence::Unknown
            && self.lifecycle.value == Lifecycle::Live
            && self.collection.value == Collection::Healthy
            && !self.correlation.response_attention_turns.contains(&turn))
        .then(|| Observed::new(PromptObservation::Submitted, evidence));
        self.activity = Observed::new(Activity::Unknown, evidence);
        if confirmed {
            self.active_turns.insert(turn, evidence.clone());
        }
        self.refresh_work_activity(evidence);
        true
    }

    fn observe_execution(
        &mut self,
        turn: String,
        signal: PromptObservation,
        evidence: &Evidence,
    ) -> bool {
        if evidence.source != Source::ProviderHook
            || evidence.confidence != Confidence::Confirmed
            || self.lifecycle.value != Lifecycle::Live
            || self.correlation.completed_turns.contains(&turn)
            || self.correlation.superseded_turns.contains(&turn)
        {
            return false;
        }
        self.confirm_gap_recovery(&turn, evidence);
        if self.collection.value != Collection::Healthy {
            return false;
        }

        let last_signal = self.prompt_observation();
        if self.correlation.current_turn.as_ref() != Some(&turn)
            && self.correlation.response_attention_turns.contains(&turn)
        {
            return false;
        }
        if let Some(current) = self.correlation.current_turn.as_ref() {
            if current != &turn {
                // An unseen turn can replace an observed response or interrupted turn
                // when its submission is missing. An open turn keeps ownership.
                if last_signal != Some(PromptObservation::Responded)
                    && !self.correlation.completed_turns.contains(current)
                {
                    return false;
                }
                let previous = current.clone();
                self.correlation.superseded_turns.insert(previous.clone());
                self.displace_prompt(previous, evidence);
            } else if last_signal == Some(PromptObservation::Responded)
                && signal != PromptObservation::ModelRequested
            {
                // Only a new model request can show that a Stop hook continued the turn.
                return false;
            }
        }
        self.correlation.current_turn = Some(turn);
        self.correlation.response_for_prompt = false;
        self.correlation.last_unkeyed_permission_ms = None;
        self.prompt_observation = Some(Observed::new(signal, evidence));
        self.activity = Observed::new(Activity::Working, evidence);
        true
    }

    fn displace_prompt(&mut self, turn: String, evidence: &Evidence) {
        let uncertain = evidence.uncertain("another prompt was observed before an input result");
        for request in self.requests.values_mut() {
            if request.state.value == RequestStatus::Pending
                && request.key.as_ref().and_then(|key| key.turn.as_deref()) == Some(turn.as_str())
            {
                request.state = Observed::new(RequestStatus::Unverified, &uncertain);
            }
        }
        self.correlation.displaced_prompts.insert(turn);
    }

    fn start_work(&mut self, key: WorkKey, evidence: &Evidence) -> bool {
        if self.was_interrupted(&key.turn)
            || evidence.confidence == Confidence::Inferred
                && key.turn.as_ref().is_some_and(|turn| {
                    self.correlation.superseded_turns.contains(turn)
                        || self.correlation.completed_turns.contains(turn)
                })
            || self.correlation.completed_work.contains(&key)
            || self.work.contains_key(&key)
        {
            return false;
        }
        if self.work.len() == MAX_SCOPES {
            self.record_gap(evidence.observed_unix_ms, "active work limit reached");
            return true;
        }
        self.work.insert(key, evidence.clone());
        self.refresh_work_activity(evidence);
        true
    }

    fn finish_work(&mut self, key: WorkKey, evidence: &Evidence) -> bool {
        self.finish_work_scope(key, evidence).1
    }

    fn finish_work_scope(&mut self, key: WorkKey, evidence: &Evidence) -> (bool, bool) {
        if evidence.confidence != Confidence::Confirmed {
            return (false, false);
        }
        let closed = self.work.remove(&key).is_some();
        let first = self.correlation.completed_work.insert(key);
        if first || closed {
            self.correlation.last_unkeyed_permission_ms = None;
        }
        if closed {
            self.refresh_work_activity(evidence);
        }
        (first, closed)
    }

    fn refresh_work_activity(&mut self, evidence: &Evidence) {
        if matches!(self.activity.value, Activity::Interrupted | Activity::Error) {
            return;
        }
        let confirmed = self
            .prompt_observation
            .iter()
            .filter(|observation| observation.value.confirms_execution())
            .map(|observation| &observation.evidence)
            .chain(self.active_turns.values())
            .chain(self.work.values())
            .find(|scope| {
                scope.confidence == Confidence::Confirmed
                    && scope.coverage_generation == self.correlation.generation
            });
        if let Some(confirmed) = confirmed {
            self.correlation.response_for_prompt = false;
            self.activity = Observed::new(Activity::Working, confirmed);
        } else if self.activity.value == Activity::Working
            || !self.work.is_empty()
            || !self.active_turns.is_empty()
        {
            let evidence = evidence.uncertain("no currently confirmed active work");
            self.activity = Observed::new(Activity::Unknown, &evidence);
        }
    }

    /// Restore a handoff's input evidence without issuing a new attention event.
    pub fn recover_input(&mut self, key: RequestKey, kind: RequestKind, evidence: &Evidence) {
        if self.lifecycle.value != Lifecycle::Live
            || !self
                .current_open_turn()
                .is_some_and(|turn| Some(turn) == key.turn.as_deref())
            || !valid_id(&key.provider_request_id)
            || self.requests.len() >= MAX_REQUESTS
            || self.request_id(&key).is_some()
        {
            return;
        }
        self.correlation.recovered_requests.insert(key.clone());
        let id = Uuid::new_v4();
        let evidence = evidence.uncertain("input outcome was not observed during daemon handoff");
        self.requests.insert(
            id,
            InputRequest {
                id,
                key: Some(key),
                kind,
                state: Observed::new(RequestStatus::Unverified, &evidence),
            },
        );
    }

    fn request_input(
        &mut self,
        key: Option<RequestKey>,
        kind: RequestKind,
        evidence: &Evidence,
        monotonic_ms: u64,
    ) -> bool {
        if key.is_none()
            && kind == RequestKind::Permission
            && self
                .correlation
                .last_unkeyed_permission_ms
                .is_some_and(|last| {
                    monotonic_ms.saturating_sub(last) < UNKEYED_PERMISSION_COALESCE_MS
                })
        {
            return false;
        }
        if let Some(key) = &key
            && (self.was_interrupted(&key.turn) || self.correlation.finished_requests.contains(key))
        {
            return false;
        }
        if let Some(key) = &key
            && let Some(id) = self.request_id(key)
        {
            if !key
                .turn
                .as_deref()
                .is_some_and(|turn| self.is_current_open_turn(turn))
                || !self.correlation.recovered_requests.remove(key)
            {
                return false;
            }
            let state = self.initial_request_state(Some(key), evidence);
            self.requests
                .get_mut(&id)
                .expect("matched request exists")
                .state = state;
            return true;
        }
        if self.requests.len() == MAX_REQUESTS {
            self.prune_closed_request();
            if self.requests.len() == MAX_REQUESTS {
                self.record_gap(evidence.observed_unix_ms, "input request limit reached");
                return true;
            }
        }

        if key.is_none() && kind == RequestKind::Permission {
            self.correlation.last_unkeyed_permission_ms = Some(monotonic_ms);
        }
        let state = self.initial_request_state(key.as_ref(), evidence);
        let id = Uuid::new_v4();
        if is_open(state.value) {
            self.add_attention(AttentionCause::Input, Some(id), evidence.observed_unix_ms);
        }
        self.requests.insert(
            id,
            InputRequest {
                id,
                key,
                kind,
                state,
            },
        );
        true
    }

    fn initial_request_state(
        &mut self,
        key: Option<&RequestKey>,
        evidence: &Evidence,
    ) -> Observed<RequestStatus> {
        if let Some(key) = key {
            if let Some(result) = self.correlation.orphan_results.remove(key) {
                self.correlation.finished_requests.insert(key.clone());
                return result.state;
            }
            if self.correlation.batch_finished_inputs.contains(key) {
                let uncertain =
                    evidence.uncertain("input batch finished without a matching result");
                return Observed::new(RequestStatus::Unverified, &uncertain);
            }
            if key
                .turn
                .as_ref()
                .is_some_and(|turn| self.correlation.displaced_prompts.contains(turn))
            {
                let uncertain = evidence.uncertain("input request belongs to a previous prompt");
                return Observed::new(RequestStatus::Unverified, &uncertain);
            }
            if evidence.confidence == Confidence::Confirmed
                && !self.correlation.expired_results.contains(key)
            {
                return Observed::new(RequestStatus::Pending, evidence);
            }
        }

        let uncertain = evidence.uncertain("input request correlation is incomplete");
        Observed::new(RequestStatus::Unverified, &uncertain)
    }

    fn resolve_input(
        &mut self,
        key: RequestKey,
        resolution: Resolution,
        evidence: &Evidence,
        monotonic_ms: u64,
    ) -> bool {
        if evidence.confidence != Confidence::Confirmed
            || self.was_interrupted(&key.turn)
            || self.correlation.finished_requests.contains(&key)
            || self.correlation.orphan_results.contains_key(&key)
            || self.correlation.expired_results.contains(&key)
        {
            return false;
        }
        let state = Observed::new(resolution.into(), evidence);
        if let Some(id) = self.request_id(&key) {
            let request = self.requests.get_mut(&id).expect("matched request exists");
            if !is_open(request.state.value) {
                return false;
            }
            request.state = state;
            self.correlation.recovered_requests.remove(&key);
            self.correlation.finished_requests.insert(key);
            self.correlation.last_unkeyed_permission_ms = None;
            return true;
        }
        if self.correlation.orphan_results.len() == MAX_ORPHANS {
            self.correlation.expired_results.insert(key);
            self.record_gap(
                evidence.observed_unix_ms,
                "unmatched input result limit reached",
            );
            return true;
        }
        let deadline_ms = monotonic_ms.saturating_add(ORPHAN_WINDOW_MS);
        self.correlation
            .orphan_results
            .insert(key, OrphanResult { deadline_ms, state });
        false
    }

    fn request_id(&self, key: &RequestKey) -> Option<Uuid> {
        self.requests
            .values()
            .find(|request| request.key.as_ref() == Some(key))
            .map(|request| request.id)
    }

    fn finish_input_batch(
        &mut self,
        turn: String,
        tools: Vec<String>,
        evidence: &Evidence,
    ) -> bool {
        if evidence.confidence != Confidence::Confirmed
            || self.correlation.interrupted_turns.contains(&turn)
        {
            return false;
        }

        let uncertain = evidence.uncertain("input batch finished without a matching result");
        let mut changed = false;
        for tool in tools {
            let key = RequestKey {
                turn: Some(turn.clone()),
                provider_request_id: tool,
            };
            if self.correlation.finished_requests.contains(&key)
                || !self.correlation.batch_finished_inputs.insert(key.clone())
            {
                continue;
            }
            if let Some(id) = self.request_id(&key)
                && let Some(request) = self.requests.get_mut(&id)
                && request.state.value == RequestStatus::Pending
            {
                request.state = Observed::new(RequestStatus::Unverified, &uncertain);
                changed = true;
            }
        }
        changed
    }

    fn prune_closed_request(&mut self) {
        let oldest = self
            .requests
            .values()
            .filter(|request| !is_open(request.state.value))
            .min_by_key(|request| request.state.evidence.observed_unix_ms)
            .map(|request| request.id);
        if let Some(id) = oldest {
            self.requests.remove(&id);
        }
    }

    fn observe_response(
        &mut self,
        response: Response,
        final_boundary: bool,
        evidence: &Evidence,
    ) -> bool {
        if response.outcome == ResponseOutcome::Observed
            && let Some(turn) = response.turn.as_deref()
        {
            // Stop proves a response for this prompt even when the provider
            // can continue the turn after all of its hooks return.
            self.confirm_gap_recovery(turn, evidence);
        }
        let mut current_boundary = false;
        let execution_observed = self
            .prompt_observation()
            .is_some_and(PromptObservation::confirms_execution);
        if self.prompt_observation.is_some()
            && evidence.source == Source::ProviderHook
            && evidence.confidence == Confidence::Confirmed
            && response
                .turn
                .as_deref()
                .is_some_and(|turn| self.is_current_open_turn(turn))
        {
            if self.prompt_observation() != Some(PromptObservation::Responded)
                || response.outcome != ResponseOutcome::Observed
            {
                self.prompt_observation = (response.outcome == ResponseOutcome::Observed)
                    .then(|| Observed::new(PromptObservation::Responded, evidence));
            }
            if execution_observed {
                self.refresh_work_activity(evidence);
            }
        }
        if !final_boundary
            && response.outcome == ResponseOutcome::Observed
            && response
                .turn
                .as_ref()
                .is_some_and(|turn| self.correlation.interrupted_turns.contains(turn))
        {
            return false;
        }
        if final_boundary
            && evidence.confidence == Confidence::Confirmed
            && let Some(turn) = &response.turn
        {
            if !self.correlation.completed_turns.insert(turn.clone()) {
                return false;
            }
            let observed_start = self.active_turns.remove(turn).is_some()
                || self.correlation.tentative_turns.contains(turn)
                || execution_observed && self.correlation.current_turn.as_ref() == Some(turn);
            current_boundary =
                observed_start && self.correlation.current_turn.as_ref() == Some(turn);
            if response.outcome == ResponseOutcome::Interrupted {
                self.interrupt_scopes(turn, evidence);
            }
            self.refresh_work_activity(evidence);
        }

        self.correlation.last_unkeyed_permission_ms = None;
        let cause = match response.outcome {
            ResponseOutcome::Observed => AttentionCause::Response,
            ResponseOutcome::Interrupted | ResponseOutcome::Failed => AttentionCause::Failure,
        };
        let new_attention = cause != AttentionCause::Response
            || response.turn.as_ref().is_none_or(|turn| {
                self.correlation
                    .response_attention_turns
                    .insert(turn.clone())
            });
        if new_attention {
            self.add_attention(cause, None, evidence.observed_unix_ms);
        }

        if current_boundary && self.collection.value == Collection::Healthy {
            let activity = match response.outcome {
                ResponseOutcome::Observed if self.can_assert_wait(evidence) => {
                    Some(Activity::AwaitingPrompt)
                }
                ResponseOutcome::Observed => None,
                ResponseOutcome::Interrupted => Some(Activity::Interrupted),
                ResponseOutcome::Failed => Some(Activity::Error),
            };
            if let Some(activity) = activity {
                self.activity = Observed::new(activity, evidence);
                self.correlation.response_for_prompt = activity == Activity::AwaitingPrompt;
            }
        }
        let is_current = self
            .correlation
            .current_turn
            .as_ref()
            .zip(response.turn.as_ref())
            .is_none_or(|(current, reported)| current == reported);
        if is_current {
            self.recent_response = Some(Observed::new(response, evidence));
        }
        true
    }

    fn interrupt_scopes(&mut self, turn: &str, evidence: &Evidence) {
        self.correlation.interrupted_turns.insert(turn.to_owned());
        self.correlation
            .recovered_requests
            .retain(|key| key.turn.as_deref() != Some(turn));
        self.work.retain(|key, _| key.turn.as_deref() != Some(turn));
        self.correlation
            .orphan_results
            .retain(|key, _| key.turn.as_deref() != Some(turn));
        for request in self.requests.values_mut() {
            if is_open(request.state.value)
                && request.key.as_ref().and_then(|key| key.turn.as_deref()) == Some(turn)
            {
                request.state = Observed::new(RequestStatus::Cancelled, evidence);
            }
        }
    }

    fn was_interrupted(&self, turn: &Option<String>) -> bool {
        turn.as_ref()
            .is_some_and(|turn| self.correlation.interrupted_turns.contains(turn))
    }

    fn can_assert_wait(&self, evidence: &Evidence) -> bool {
        evidence.confidence == Confidence::Confirmed
            && self.collection.value == Collection::Healthy
            && !self
                .prompt_observation()
                .is_some_and(PromptObservation::confirms_execution)
            && self.active_turns.is_empty()
            && self.work.is_empty()
    }

    fn observe_process(&mut self, value: ProcessLiveness, evidence: &Evidence) -> bool {
        if !matches!(evidence.source, Source::ProcessProbe | Source::ChildExit)
            || (value != ProcessLiveness::Unknown && evidence.confidence != Confidence::Confirmed)
        {
            return false;
        }
        if let ProcessLiveness::Exited { code } = self.process.value {
            return code.is_none()
                && matches!(value, ProcessLiveness::Exited { code: Some(_) })
                && replace(&mut self.process, value, evidence);
        }
        let changed = replace(&mut self.process, value, evidence);
        if matches!(value, ProcessLiveness::Exited { .. })
            && !matches!(self.lifecycle.value, Lifecycle::Ended(_))
        {
            self.end(EndReason::ProcessExited, evidence);
            return true;
        }
        changed
    }

    fn end(&mut self, reason: EndReason, evidence: &Evidence) {
        self.prompt_observation = None;
        self.lifecycle = Observed::new(Lifecycle::Ended(reason), evidence);
        self.activity = Observed::new(Activity::Unknown, evidence);
        self.active_turns.clear();
        self.work.clear();
        self.correlation.orphan_results.clear();
        self.correlation.recovered_requests.clear();
        self.correlation.last_unkeyed_permission_ms = None;
        for request in self
            .requests
            .values_mut()
            .filter(|request| is_open(request.state.value))
        {
            request.state = Observed::new(RequestStatus::Cancelled, evidence);
        }
    }

    fn observe_collection(&mut self, health: Collection, evidence: &Evidence) -> bool {
        if health == Collection::Healthy && evidence.confidence != Confidence::Confirmed {
            return false;
        }
        self.correlation.gap_recovery = GapRecovery::None;
        let mut evidence = evidence.clone();
        if health != Collection::Healthy {
            self.prompt_observation = None;
            self.correlation.generation = self.correlation.generation.saturating_add(1);
            evidence.coverage_generation = self.correlation.generation;
            self.correlation.response_for_prompt = false;
            let uncertain = evidence.uncertain("agent collection coverage changed");
            self.activity = Observed::new(Activity::Unknown, &uncertain);
            for request in self.requests.values_mut() {
                if request.state.value == RequestStatus::Pending {
                    request.state = Observed::new(RequestStatus::Unverified, &uncertain);
                }
            }
        }
        replace(&mut self.collection, health, &evidence)
    }

    pub fn has_hook_delivery_gap(&self) -> bool {
        !matches!(self.correlation.gap_recovery, GapRecovery::None)
    }

    fn observe_hook_gap(&mut self, evidence: &Evidence) -> bool {
        // An identity or correlation failure already recorded for this context
        // requires a verified context boundary, even if delivery also fails.
        if self.collection.value == Collection::GapDetected && !self.has_hook_delivery_gap() {
            return false;
        }
        let changed = self.observe_collection(Collection::GapDetected, evidence);
        if self.lifecycle.value == Lifecycle::Live {
            self.correlation.gap_recovery = GapRecovery::AwaitingPrompt;
        }
        changed
    }

    fn confirm_gap_recovery(&mut self, turn: &str, evidence: &Evidence) {
        let GapRecovery::AwaitingTurn { id, submission } = &self.correlation.gap_recovery else {
            return;
        };
        if id != turn
            || self.correlation.current_turn.as_deref() != Some(turn)
            || self.correlation.completed_turns.contains(id)
            || evidence.source != Source::ProviderHook
            || evidence.confidence != Confidence::Confirmed
        {
            return;
        }
        let submission = Observed::new(PromptObservation::Submitted, submission);
        self.observe_collection(Collection::Healthy, evidence);
        self.prompt_observation = Some(submission);
        self.active_turns.retain(|key, _| key == turn);
        self.work.retain(|key, _| key.turn.as_deref() == Some(turn));
    }

    fn record_gap(&mut self, unix_ms: u64, reason: &str) {
        let evidence = Evidence {
            source: Source::Collector,
            source_version: env!("CARGO_PKG_VERSION").to_owned(),
            observed_unix_ms: unix_ms,
            provider_unix_ms: None,
            provider_event_id: None,
            confidence: Confidence::Confirmed,
            uncertainty: Some(reason.to_owned()),
            coverage_generation: self.correlation.generation,
        };
        self.observe_collection(Collection::GapDetected, &evidence);
    }

    fn add_attention(&mut self, cause: AttentionCause, request_id: Option<Uuid>, unix_ms: u64) {
        if self.attention.len() == MAX_ATTENTION
            && let Some(id) = self
                .attention
                .values()
                .min_by_key(|attention| {
                    (
                        attention.acknowledged_unix_ms.is_none(),
                        attention.created_unix_ms,
                    )
                })
                .map(|attention| attention.id)
        {
            self.attention.remove(&id);
        }
        let id = Uuid::new_v4();
        self.attention.insert(
            id,
            Attention {
                id,
                cause,
                created_unix_ms: unix_ms,
                acknowledged_unix_ms: None,
                request_id,
            },
        );
    }
}

fn is_open(status: RequestStatus) -> bool {
    matches!(status, RequestStatus::Pending | RequestStatus::Unverified)
}

fn replace<T: PartialEq>(slot: &mut Observed<T>, value: T, evidence: &Evidence) -> bool {
    let next = Observed::new(value, evidence);
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

impl Observation {
    fn is_bounded(&self) -> bool {
        if self.delivery_id.is_nil()
            || self.evidence.source_version.len() > MAX_EVIDENCE_TEXT_BYTES
            || self
                .evidence
                .uncertainty
                .as_ref()
                .is_some_and(|text| text.len() > MAX_EVIDENCE_TEXT_BYTES)
            || !valid_optional_id(&self.evidence.provider_event_id)
        {
            return false;
        }
        match &self.kind {
            ObservationKind::TurnStarted(turn)
            | ObservationKind::InteractivePromptSubmitted(turn)
            | ObservationKind::ModelRequested(turn)
            | ObservationKind::ModelAttemptFinished(turn) => valid_id(turn),
            ObservationKind::WorkStarted(key)
            | ObservationKind::WorkFinished(key)
            | ObservationKind::ToolExecuted(key) => {
                valid_optional_id(&key.turn) && valid_id(&key.item)
            }
            ObservationKind::InputRequested { key: Some(key), .. }
            | ObservationKind::InputResolved { key, .. } => {
                valid_optional_id(&key.turn) && valid_id(&key.provider_request_id)
            }
            ObservationKind::InputBatchFinished { turn, tools } => {
                valid_id(turn)
                    && (1..=MAX_SCOPES).contains(&tools.len())
                    && tools.iter().all(|tool| valid_id(tool))
            }
            ObservationKind::Response { response, .. } => valid_optional_id(&response.turn),
            ObservationKind::ContextEnded(EndReason::ProcessExited) => false,
            _ => true,
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES
}

fn valid_optional_id(id: &Option<String>) -> bool {
    id.as_deref().is_none_or(valid_id)
}
