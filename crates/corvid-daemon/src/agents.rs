mod children;
mod hooks;
mod retained;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use corvid_core::agent::{
    AgentRun, Badge, Collection, Confidence, EndReason, Evidence, Lifecycle, Observation,
    ObservationKind, ProcessLiveness, Provider, RequestStatus, RunIdentity, Source,
};
use corvid_core::layout::Location;
use corvid_protocol::wire::{
    AgentBadge, AgentCollection, AgentInfo, AgentList, AgentProcessState, CollectorStatus,
    ProcessIdentity,
};
use uuid::Uuid;

use crate::history::RunRecord;
use crate::osc_agents::OscAgents;
use crate::process::{HookProducer, Incarnation, ProcessImage};
use crate::projection;
use crate::provider::qualified_version;
use crate::publication::{Group, Projection};
use crate::workspaces::WeakRegistry;
use children::{ChildEntry, ChildKey};

pub(crate) use crate::hook_data::Hook;
pub(crate) use retained::RetainedAgent;

const RETAINED_RUNS: usize = 64;

#[derive(Default)]
pub(crate) struct Agents {
    runs: BTreeMap<Uuid, ManagedRun>,
    retired: VecDeque<Uuid>,
    launches: BTreeMap<Uuid, Launch>,
    dirty: BTreeSet<Uuid>,
    osc: OscAgents,
}

struct Launch {
    observer_epoch: Option<Uuid>,
    retained: Option<crate::handoff::RetainedCoverage>,
    resume_key: Option<corvid_core::agent::AgentSessionKey>,
    current: Uuid,
    qualified: bool,
    owner: Option<ProcessImage>,
    restart_path: Option<Arc<Path>>,
    producer: Option<HookProducer>,
    sessions: BTreeSet<String>,
    context_deliveries: VecDeque<Uuid>,
    notified_turn: Option<String>,
    local_turn_seq: u64,
    resume: Option<PendingResume>,
    resume_turns: BTreeSet<String>,
    gap: bool,
    ambiguous: bool,
}

struct PendingResume {
    turn: String,
    deadline_ms: u64,
}

pub(crate) enum HookBinding {
    Starting,
    Owned(ProcessImage, Option<Arc<Path>>),
    Unavailable,
}

struct ManagedRun {
    run: AgentRun,
    location: Location,
    process: Option<Incarnation>,
    qualified_version: Option<&'static str>,
    published: bool,
    terminal_available: bool,
    children: BTreeMap<ChildKey, ChildEntry>,
    child_coverage_gap: bool,
}

impl Agents {
    pub(crate) fn observer_check(&self, terminal: Uuid) -> Option<crate::collector::ObserverCheck> {
        self.launches.values().find_map(|launch| {
            let record = self.runs.get(&launch.current)?;
            if record.run.identity.terminal_id != terminal
                || !record.terminal_available
                || !launch.qualified
                || launch.ambiguous
                || launch.producer.is_none()
                || launch.resume.is_some()
                || !(record.run.has_hook_delivery_gap()
                    || matches!(
                        launch.retained,
                        Some(crate::handoff::RetainedCoverage::DeliveryGap)
                    ))
            {
                return None;
            }
            Some(crate::collector::ObserverCheck {
                run: launch.current,
                owner: launch.owner?,
            })
        })
    }

    pub(crate) fn pending_input_panes(&self) -> BTreeSet<Uuid> {
        let mut panes: BTreeSet<Uuid> = self
            .runs
            .values()
            .filter(|record| {
                record.terminal_available
                    && matches!(record.run.badge(), corvid_core::agent::Badge::NeedsInput(_))
            })
            .map(|record| record.location.pane)
            .collect();
        panes.extend(self.osc.pending_input_panes());
        panes
    }

    pub(crate) fn resume_observations(
        &self,
    ) -> Vec<(Location, Option<corvid_core::agent::AgentSessionKey>)> {
        self.launches
            .values()
            .filter_map(|launch| {
                let record = self.runs.get(&launch.current)?;
                (record.published
                    && launch.producer.is_some()
                    && self.dirty.contains(&launch.current)
                    && record.run.process.value == ProcessLiveness::Running)
                    .then(|| (record.location, launch.resume_key.clone()))
            })
            .collect()
    }

    pub(crate) fn confirmed_session(
        &self,
        terminal: Uuid,
    ) -> Option<corvid_core::agent::AgentSessionKey> {
        self.launches.values().find_map(|launch| {
            let record = self.runs.get(&launch.current)?;
            (record.run.identity.terminal_id == terminal
                && record.run.process.value == ProcessLiveness::Running)
                .then(|| launch.resume_key.clone())
                .flatten()
        })
    }

    pub(crate) fn terminal_unavailable(&mut self, terminal: Uuid) {
        for (id, record) in &mut self.runs {
            if record.run.identity.terminal_id == terminal && record.terminal_available {
                record.terminal_available = false;
                self.dirty.insert(*id);
            }
        }
    }

    pub(crate) fn reserve_shell(
        &mut self,
        location: Location,
        terminal: Uuid,
        provider: Provider,
        owner: ProcessImage,
        restart_path: Option<Arc<Path>>,
    ) -> Uuid {
        let association = self.reserve(location, terminal, provider, true);
        let launch = self
            .launches
            .get_mut(&association)
            .expect("reserved launch");
        launch.owner = Some(owner);
        launch.restart_path = restart_path;
        association
    }

    pub(crate) fn retire_shell(&mut self, association: Uuid, liveness: ProcessLiveness) {
        for record in self.runs.values_mut().filter(|record| {
            record.run.identity.launch_association == association
                && record.run.identity.parent_run_id.is_none()
                && record.published
        }) {
            record.observe_process(liveness, None, Source::ProcessProbe);
            if liveness == ProcessLiveness::Unknown
                && !matches!(record.run.lifecycle.value, Lifecycle::Ended(_))
            {
                let mut observed = evidence(Source::ProcessProbe, Confidence::Confirmed);
                observed.uncertainty =
                    Some("shell agent launch retired without process exit evidence".to_owned());
                record.apply(
                    Uuid::new_v4(),
                    ObservationKind::ContextEnded(EndReason::ContextReplaced),
                    observed,
                );
            }
            self.dirty.insert(record.run.identity.id);
        }
        self.retire_launch(association);
    }

    fn reserve(
        &mut self,
        location: Location,
        terminal_id: Uuid,
        provider: Provider,
        qualified: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let association = Uuid::new_v4();
        let identity = RunIdentity {
            id,
            terminal_id,
            launch_association: association,
            provider,
            provider_session: None,
            parent_run_id: None,
            actor: None,
        };
        self.runs.insert(
            id,
            ManagedRun {
                run: AgentRun::new(identity, evidence(Source::Launch, Confidence::Unknown)),
                location,
                process: None,
                qualified_version: qualified.then(|| qualified_version(provider)),
                published: false,
                terminal_available: false,
                children: BTreeMap::new(),
                child_coverage_gap: false,
            },
        );
        self.launches.insert(
            association,
            Launch {
                observer_epoch: None,
                retained: None,
                resume_key: None,
                current: id,
                qualified,
                owner: None,
                restart_path: None,
                producer: None,
                sessions: BTreeSet::new(),
                context_deliveries: VecDeque::new(),
                notified_turn: None,
                local_turn_seq: 0,
                resume: None,
                resume_turns: BTreeSet::new(),
                gap: false,
                ambiguous: false,
            },
        );
        association
    }

    fn retire(&mut self, id: Uuid) {
        let Some(record) = self.runs.get_mut(&id) else {
            return;
        };
        if !record.published {
            self.runs.remove(&id);
            return;
        }
        record.terminal_available = false;
        self.dirty.insert(id);
        self.end_children(id);
        self.retired.push_back(id);
        if self.retired.len() > RETAINED_RUNS
            && let Some(oldest) = self.retired.pop_front()
        {
            if let Some(expired) = self.runs.remove(&oldest) {
                for child in expired.children.values().filter_map(ChildEntry::run) {
                    self.runs.remove(&child);
                    self.dirty.insert(child);
                }
            }
            self.dirty.insert(oldest);
        }
    }

    pub(crate) fn retire_launch(&mut self, association: Uuid) {
        if let Some(launch) = self.launches.remove(&association) {
            self.retire(launch.current);
        }
    }

    pub(crate) fn take_projections(&mut self) -> impl Iterator<Item = Projection> + '_ {
        let mut projections: Vec<Projection> = std::mem::take(&mut self.dirty)
            .into_iter()
            .map(|id| {
                let entries = self
                    .runs
                    .get(&id)
                    .filter(|record| record.published)
                    .map_or_else(Vec::new, |record| {
                        projection::agent(&record.run, record.info())
                    });
                (Group::Agent(id), entries)
            })
            .collect();
        projections.extend(self.osc.take_projections());
        projections.into_iter()
    }

    pub(crate) fn changed_history(&self, epoch: Uuid) -> impl Iterator<Item = RunRecord> + '_ {
        self.dirty.iter().filter_map(move |id| {
            let record = self.runs.get(id).filter(|record| record.published)?;
            Some(RunRecord::capture(epoch, &record.run, record.location))
        })
    }

    pub(crate) fn inventory(&self) -> AgentList {
        let mut agents: Vec<AgentInfo> = self
            .runs
            .values()
            .filter(|record| record.published)
            .map(ManagedRun::info)
            .collect();
        agents.extend(self.osc.inventory());
        AgentList { agents }
    }

    pub(crate) fn collector_status(&self) -> CollectorStatus {
        let mut status = CollectorStatus::default();
        let current = self
            .launches
            .values()
            .filter_map(|launch| self.runs.get(&launch.current));
        for record in current.filter(|record| {
            record.published
                && !matches!(record.run.lifecycle.value, Lifecycle::Ended(_))
                && !matches!(record.run.process.value, ProcessLiveness::Exited { .. })
        }) {
            match record.run.collection.value {
                Collection::Healthy => status.healthy_runs += 1,
                Collection::NotRegistered => status.not_registered_runs += 1,
                Collection::Degraded => status.degraded_runs += 1,
                Collection::GapDetected => status.gap_detected_runs += 1,
                Collection::Unsupported => status.unsupported_runs += 1,
            }
        }
        status
    }

    pub(crate) fn relocate_terminal(&mut self, terminal: Uuid, location: Location) {
        for record in self.runs.values_mut() {
            if record.run.identity.terminal_id == terminal {
                record.location = location;
                self.dirty.insert(record.run.identity.id);
            }
        }
    }

    pub(crate) fn tick(&mut self) {
        let monotonic = monotonic_ms();
        let wall = unix_ms();
        for launch in self.launches.values_mut() {
            let Some(record) = self.runs.get_mut(&launch.current) else {
                continue;
            };
            let expired = launch.expire_resume(record, monotonic);
            if record.run.tick(monotonic, wall) || expired {
                self.dirty.insert(launch.current);
            }
        }
    }

    pub(crate) fn acknowledge(&mut self, run: Uuid, attention: Uuid) -> Option<u64> {
        if let Some(record) = self.runs.get_mut(&run).filter(|record| record.published) {
            if record.run.acknowledge(attention, unix_ms()) {
                self.dirty.insert(run);
            }
            return record.run.attention.get(&attention)?.acknowledged_unix_ms;
        }
        self.osc.acknowledge(run, attention)
    }

    pub(crate) fn focus_terminal(&self, run: Uuid) -> Option<(Uuid, Option<ProcessImage>)> {
        if let Some(record) = self.runs.get(&run) {
            let identity = &record.run.identity;
            let launch = self.launches.get(&identity.launch_association)?;
            let owner = launch.owner?;
            return (launch.current == run
                && identity.parent_run_id.is_none()
                && record.published
                && record.terminal_available
                && !matches!(record.run.lifecycle.value, Lifecycle::Ended(_))
                && record.run.process.value == ProcessLiveness::Running)
                .then_some((identity.terminal_id, Some(owner)));
        }
        self.osc
            .focus_terminal(run)
            .map(|terminal| (terminal, None))
    }

    fn active_hook_run_id(&self, terminal_id: Uuid) -> Option<Uuid> {
        self.launches.values().find_map(|launch| {
            let record = self.runs.get(&launch.current)?;
            (record.run.identity.terminal_id == terminal_id
                && record.published
                && record.terminal_available
                && !matches!(record.run.lifecycle.value, Lifecycle::Ended(_)))
            .then_some(launch.current)
        })
    }

    pub(crate) fn record_program_status(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        status: Option<&corvid_protocol::wire::ProgramStatus>,
    ) {
        if let Some(run_id) = self.active_hook_run_id(terminal_id)
            && let Some(record) = self.runs.get_mut(&run_id)
        {
            let changed = if record.run.collection.value == Collection::Healthy {
                self.osc
                    .promote_blocked_on_healthy_run(terminal_id, &mut record.run, status)
            } else {
                self.osc
                    .apply_status_to_existing_run(terminal_id, &mut record.run, status)
            };
            if changed {
                self.dirty.insert(run_id);
            }
            return;
        }
        self.osc
            .record_program_status(terminal_id, location, status);
    }

    pub(crate) fn record_terminal_notifications(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        notifications: &[corvid_protocol::wire::TerminalNotification],
    ) -> bool {
        if let Some(run_id) = self.active_hook_run_id(terminal_id)
            && let Some(record) = self.runs.get_mut(&run_id)
        {
            let healthy = record.run.collection.value == Collection::Healthy;
            let changed = self.osc.record_terminal_notifications(
                terminal_id,
                location,
                notifications,
                Some(&mut record.run),
                healthy,
            );
            if changed {
                self.dirty.insert(run_id);
            }
            return changed;
        }
        self.osc
            .record_terminal_notifications(terminal_id, location, notifications, None, false)
    }

    pub(crate) fn record_terminal_input(&mut self, terminal_id: Uuid) -> bool {
        if let Some(run_id) = self.active_hook_run_id(terminal_id)
            && let Some(record) = self.runs.get_mut(&run_id)
        {
            let changed = self
                .osc
                .record_terminal_input(terminal_id, Some(&mut record.run));
            if changed {
                self.dirty.insert(run_id);
            }
            return changed;
        }
        self.osc.record_terminal_input(terminal_id, None)
    }

    pub(crate) fn retire_osc_terminal(&mut self, terminal_id: Uuid) {
        self.osc.retire_terminal(terminal_id);
    }

    pub(crate) fn binding(&self, association: Uuid) -> HookBinding {
        let Some(launch) = self.launches.get(&association) else {
            return HookBinding::Unavailable;
        };
        if launch.qualified
            && let Some(owner) = launch.owner
        {
            return HookBinding::Owned(owner, launch.restart_path.clone());
        }
        if launch.qualified
            && self
                .runs
                .get(&launch.current)
                .is_some_and(|run| !run.published)
        {
            HookBinding::Starting
        } else {
            HookBinding::Unavailable
        }
    }
}

impl ManagedRun {
    fn info(&self) -> AgentInfo {
        let run = &self.run;
        let (process, exit_code) = projection::process(run.process.value);
        let (badge, pending_requests) = wire_badge(run.badge());
        let collection = match run.collection.value {
            Collection::NotRegistered => AgentCollection::NotRegistered,
            Collection::Healthy => AgentCollection::Healthy,
            Collection::Degraded => AgentCollection::Degraded,
            Collection::GapDetected => AgentCollection::GapDetected,
            Collection::Unsupported => AgentCollection::Unsupported,
        };
        AgentInfo {
            agent_run_id: run.identity.id.to_string(),
            terminal_id: run.identity.terminal_id.to_string(),
            location: Some(projection::selection(self.location)),
            provider: crate::provider::contract(run.identity.provider).wire_id,
            process: process as i32,
            process_identity: self.process.map(|identity| ProcessIdentity {
                pid: identity.pid,
                boot_id: identity.boot_id.to_string(),
                start_ticks: identity.birth.wire_value(),
                foreground_group: identity.foreground_group,
            }),
            process_observed_unix_ms: run.process.evidence.observed_unix_ms,
            exit_code,
            badge: badge as i32,
            pending_requests,
            terminal_available: self.terminal_available && process == AgentProcessState::Running,
            provider_session_id: run.identity.provider_session.clone(),
            collection: collection as i32,
            unverified_requests: self.request_count(RequestStatus::Unverified),
            resolved_requests: self.request_count(RequestStatus::Resolved),
            response_observed_unix_ms: run
                .recent_response
                .as_ref()
                .map(|response| response.evidence.observed_unix_ms),
            end_reason: projection::end_reason(run.lifecycle.value) as i32,
            prompt_observation: projection::prompt_observation(run),
            prompt_observed_unix_ms: run
                .prompt_observation
                .as_ref()
                .map(|observation| observation.evidence.observed_unix_ms),
            qualified_provider_version: self.qualified_version.map(str::to_owned),
            cancelled_requests: self.request_count(RequestStatus::Cancelled),
            adapter: Some(crate::provider::adapter(
                run.identity.provider,
                self.qualified_version.is_some(),
            )),
            parent_run_id: run.identity.parent_run_id.map(|id| id.to_string()),
            actor_id: run.identity.actor.clone(),
            child_coverage_gap: self.child_coverage_gap,
        }
    }

    fn request_count(&self, status: RequestStatus) -> u32 {
        self.run
            .requests
            .values()
            .filter(|request| request.state.value == status)
            .count() as u32
    }

    fn observe_process(
        &mut self,
        liveness: ProcessLiveness,
        identity: Option<Incarnation>,
        source: Source,
    ) -> bool {
        let previous = self.process;
        if let Some(identity) = identity {
            self.process = Some(identity);
        }
        if liveness != ProcessLiveness::Running
            && let Some(process) = &mut self.process
        {
            process.foreground_group = None;
        }
        let confidence = if liveness == ProcessLiveness::Unknown {
            Confidence::Unknown
        } else {
            Confidence::Confirmed
        };
        let changed = self.apply(
            Uuid::new_v4(),
            ObservationKind::Process(liveness),
            evidence(source, confidence),
        );
        changed || previous != self.process
    }

    fn apply(&mut self, delivery_id: Uuid, kind: ObservationKind, evidence: Evidence) -> bool {
        let observation = Observation {
            run_id: self.run.identity.id,
            delivery_id,
            evidence,
            kind,
        };
        self.run.apply(observation, monotonic_ms())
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

pub(crate) fn evidence(source: Source, confidence: Confidence) -> Evidence {
    Evidence {
        source,
        source_version: env!("CARGO_PKG_VERSION").to_owned(),
        observed_unix_ms: unix_ms(),
        provider_unix_ms: None,
        provider_event_id: None,
        confidence,
        uncertainty: (confidence == Confidence::Unknown)
            .then(|| "process evidence unavailable".to_owned()),
        coverage_generation: 0,
    }
}

fn unix_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn monotonic_ms() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    u64::try_from(ORIGIN.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) struct ManagedLaunch {
    registry: WeakRegistry,
    pub(crate) association: Uuid,
}

impl ManagedLaunch {
    pub(crate) fn reserve(
        registry: &WeakRegistry,
        location: Location,
        terminal: Uuid,
        provider: Provider,
        qualified: bool,
        restart_path: Option<Arc<Path>>,
    ) -> Result<Self> {
        let association = registry
            .request(move |registry| {
                let agents = &mut registry.agents;
                let association = agents.reserve(location, terminal, provider, qualified);
                agents
                    .launches
                    .get_mut(&association)
                    .expect("reserved launch")
                    .restart_path = restart_path;
                association
            })
            .context("workspace coordinator is shutting down")?;
        Ok(Self {
            registry: registry.clone(),
            association,
        })
    }

    pub(crate) fn started(
        &self,
        liveness: ProcessLiveness,
        source: Source,
        incarnation: Option<Incarnation>,
        owner: Option<ProcessImage>,
    ) {
        let association = self.association;
        self.registry.request(move |registry| {
            let agents = &mut registry.agents;
            let Some(launch) = agents.launches.get_mut(&association) else {
                return;
            };
            launch.owner = owner;
            let Some(record) = agents.runs.get_mut(&launch.current) else {
                return;
            };
            record.observe_process(liveness, incarnation, source);
            if !launch.qualified || launch.owner.is_none() {
                let health = if launch.qualified {
                    Collection::Degraded
                } else {
                    Collection::Unsupported
                };
                let mut evidence = evidence(Source::Collector, Confidence::Confirmed);
                let reason = if launch.qualified {
                    "process ownership unavailable"
                } else {
                    "provider executable or version banner was not recognized"
                };
                evidence.uncertainty = Some(reason.to_owned());
                record.apply(
                    Uuid::new_v4(),
                    ObservationKind::Collection(health),
                    evidence,
                );
            }
            record.published = true;
            record.terminal_available = launch.owner.is_some();
            agents.dirty.insert(launch.current);
            let terminal = record.run.identity.terminal_id;
            let location = record.location;
            agents.osc.retire_terminal(terminal);
            registry.terminal_started(terminal, location);
        });
    }

    pub(crate) fn image_changed(&self, identity: Incarnation) {
        let association = self.association;
        self.registry.request(move |registry| {
            let agents = &mut registry.agents;
            let Some(launch) = agents.launches.get_mut(&association) else {
                return;
            };
            launch.owner = None;
            launch.resume_key = None;
            let current_id = launch.current;
            let Some(current) = agents.runs.get_mut(&current_id) else {
                return;
            };
            current.terminal_available = false;
            current.observe_process(
                ProcessLiveness::Running,
                Some(identity),
                Source::ProcessProbe,
            );
            let mut observed = evidence(Source::ProcessProbe, Confidence::Confirmed);
            observed.uncertainty = Some("managed process changed its executable image".to_owned());
            current.apply(
                Uuid::new_v4(),
                ObservationKind::ContextEnded(EndReason::ContextReplaced),
                observed,
            );
            agents.dirty.insert(current_id);
            agents.end_children(current_id);
            registry.publish(Vec::new());
        });
    }

    pub(crate) fn observe(
        &self,
        liveness: ProcessLiveness,
        identity: Option<Incarnation>,
        source: Source,
    ) {
        let association = self.association;
        self.registry.request(move |registry| {
            let agents = &mut registry.agents;
            for record in agents.runs.values_mut().filter(|record| {
                record.run.identity.launch_association == association
                    && record.run.identity.parent_run_id.is_none()
            }) {
                if record.observe_process(liveness, identity, source) {
                    agents.dirty.insert(record.run.identity.id);
                }
            }
            registry.publish(Vec::new());
        });
    }
}

impl Drop for ManagedLaunch {
    fn drop(&mut self) {
        let association = self.association;
        self.registry.defer(move |registry| {
            registry.agents.retire_launch(association);
            registry.publish(Vec::new());
        });
    }
}
