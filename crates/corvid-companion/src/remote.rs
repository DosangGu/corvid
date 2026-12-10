use std::collections::{BTreeMap, BTreeSet};

use corvid_protocol::ProtocolFault;
use corvid_protocol::snapshot::{
    ProjectedAgent, SynchronizedSnapshot, is_attention_unlinked_input, project_snapshot,
};
use corvid_protocol::wire::snapshot_entity::Body;
use corvid_protocol::wire::{
    AgentActivity, AgentBadge, AgentCollection, AttentionReason, EvidenceConfidence,
    PresentedAttention, PresentedRun, PresentedRunKey, PromptObservation, RunAvailability,
};
use uuid::Uuid;

use crate::{RunKey, RunObservation};

#[cfg(test)]
mod tests;

pub(crate) struct Remote {
    pub(crate) epoch: Uuid,
    pub(crate) sequence: u64,
    pub(crate) bindings: BTreeMap<Uuid, u64>,
    pub(crate) runs: BTreeMap<RunKey, ObservedRun>,
    pub(crate) panes: BTreeSet<Uuid>,
    pub(crate) attention: Vec<PresentedAttention>,
    pub(crate) omitted_attention: u32,
}

pub(crate) struct ObservedRun {
    pub(crate) observation: RunObservation,
    pub(crate) display: PresentedRun,
    pub(crate) retire: bool,
    latest_alert: Option<(u64, String)>,
    latest_result: Option<(u64, bool)>,
    latest_unlinked_input: Option<u64>,
}

impl Remote {
    pub(crate) fn read(
        cache: &SynchronizedSnapshot,
        controller: &str,
    ) -> Result<Self, ProtocolFault> {
        let projection = project_snapshot(cache)?;
        let host = projection.host_id;
        let epoch = projection.epoch;
        let mut remote = Self {
            epoch,
            sequence: projection.sequence,
            bindings: BTreeMap::new(),
            runs: BTreeMap::new(),
            panes: projection.panes.clone(),
            attention: Vec::new(),
            omitted_attention: 0,
        };
        for entry in cache.snapshot().entities() {
            if let Some(Body::Client(client)) = &entry.body
                && client.active_selection().is_some()
                && let Some(binding) = client
                    .bindings
                    .iter()
                    .find(|binding| binding.controller_id == controller)
            {
                remote
                    .bindings
                    .insert(parse_id(&client.client_id)?, binding.binding_revision);
            }
        }
        let winners = projection.pane_winners();
        for (agent_run_id, agent) in &projection.agents {
            let key = RunKey {
                host,
                epoch,
                run: *agent_run_id,
            };
            let superseded = agent.pane_present
                && !agent.retire
                && agent
                    .location
                    .as_ref()
                    .and_then(|loc| winners.get(&loc.pane_id))
                    .is_some_and(|winner| winner != agent_run_id);
            let mut observed = ObservedRun::from_projected(key, agent);
            if superseded {
                observed.observation.eligible = false;
                observed.retire = true;
            }
            remote.runs.insert(key, observed);
        }
        for alert in &projection.attention {
            let key = RunKey {
                host,
                epoch,
                run: alert.agent_run_id,
            };
            if let Some(run) = remote.runs.get_mut(&key) {
                match AttentionReason::try_from(alert.reason) {
                    Ok(AttentionReason::Input) if alert.request_pending_confirmed => {
                        run.note_pending_since(alert.created_unix_ms);
                    }
                    Ok(AttentionReason::Input)
                        if is_attention_unlinked_input(alert, run.display.last_badge) =>
                    {
                        run.latest_unlinked_input =
                            run.latest_unlinked_input.max(Some(alert.created_unix_ms));
                    }
                    Ok(AttentionReason::Response | AttentionReason::Failure) => {
                        run.latest_result = run.latest_result.max(Some((
                            alert.created_unix_ms,
                            alert.acknowledged_unix_ms.is_some(),
                        )));
                    }
                    _ => {}
                }
                if alert.acknowledged_unix_ms.is_some() {
                    continue;
                }
                remote.attention.push(PresentedAttention {
                    run: Some(key.into()),
                    attention_id: alert.attention_id.clone(),
                    reason: alert.reason,
                    created_unix_ms: alert.created_unix_ms,
                    provider: run.display.provider,
                    request_status: alert.request_status,
                    request_kind: alert.request_kind,
                    session_title: run.display.session_title.clone(),
                    provider_id: run.display.provider_id.clone(),
                });
                run.display.unseen_attention += 1;
                let latest = (alert.created_unix_ms, alert.attention_id.clone());
                if run.latest_alert.as_ref().is_none_or(|old| *old < latest) {
                    run.display.latest_unseen_attention_id = Some(latest.1.clone());
                    run.latest_alert = Some(latest);
                }
            }
        }
        for req in &projection.requests {
            let key = RunKey {
                host,
                epoch,
                run: req.agent_run_id,
            };
            if let Some(run) = remote.runs.get_mut(&key) {
                run.display.last_observed_unix_ms = run
                    .display
                    .last_observed_unix_ms
                    .max((req.observed_unix_ms != 0).then_some(req.observed_unix_ms));
                if req.pending_confirmed {
                    run.note_pending_since(req.observed_unix_ms);
                    run.display.confidence = req.confidence;
                }
            }
        }
        remote.attention.sort_unstable_by(|a, b| {
            (b.created_unix_ms, &b.attention_id).cmp(&(a.created_unix_ms, &a.attention_id))
        });
        remote.omitted_attention = remote
            .attention
            .len()
            .saturating_sub(crate::PRESENTATION_ATTENTION_LIMIT)
            as u32;
        remote
            .attention
            .truncate(crate::PRESENTATION_ATTENTION_LIMIT);
        for run in remote.runs.values_mut() {
            if run.display.pending_since_unix_ms.is_none()
                && let Some(time) = run.latest_unlinked_input
            {
                run.note_pending_since(time);
            }
            let active = run.display.last_badge == AgentBadge::Working as i32
                || PromptObservation::try_from(run.display.prompt_observation).is_ok_and(
                    |observation| {
                        observation == PromptObservation::Submitted
                            || observation.confirms_execution()
                    },
                );
            if !active {
                run.display.new_result_unix_ms = run
                    .latest_result
                    .filter(|(time, acknowledged)| *time != 0 && !acknowledged)
                    .map(|(time, _)| time);
            }
        }
        Ok(remote)
    }
}

impl ObservedRun {
    #[cfg(test)]
    pub(crate) fn for_test(observation: RunObservation, display: PresentedRun) -> Self {
        Self {
            observation,
            display,
            retire: false,
            latest_alert: None,
            latest_result: None,
            latest_unlinked_input: None,
        }
    }

    fn note_pending_since(&mut self, time: u64) {
        if time != 0 {
            let since = &mut self.display.pending_since_unix_ms;
            *since = Some(since.map_or(time, |old| old.min(time)));
        }
    }

    fn from_projected(key: RunKey, agent: &ProjectedAgent) -> Self {
        let summary = &agent.summary;
        let availability = if agent.navigable {
            RunAvailability::Available
        } else {
            RunAvailability::CheckNeeded
        };
        let evidence = if summary.badge == AgentBadge::ResponseObserved as i32 {
            agent.response_evidence.as_ref()
        } else {
            agent.activity_evidence.as_ref()
        };
        let (last_badge, confidence) = if summary.badge == AgentBadge::Unknown as i32
            && summary.collection == AgentCollection::Degraded as i32
            && summary.pending_requests == 0
            && summary.unverified_requests == 0
        {
            match AgentActivity::try_from(agent.activity) {
                Ok(AgentActivity::Working) => (
                    AgentBadge::Working as i32,
                    EvidenceConfidence::Inferred as i32,
                ),
                Ok(AgentActivity::AwaitingPrompt) => {
                    let badge = if agent.prompt_observation == PromptObservation::Responded as i32 {
                        AgentBadge::ResponseObserved
                    } else {
                        AgentBadge::Ready
                    };
                    (badge as i32, EvidenceConfidence::Inferred as i32)
                }
                Ok(AgentActivity::Interrupted) => (
                    AgentBadge::Interrupted as i32,
                    EvidenceConfidence::Inferred as i32,
                ),
                Ok(AgentActivity::Error) => (
                    AgentBadge::Error as i32,
                    EvidenceConfidence::Inferred as i32,
                ),
                _ => (
                    summary.badge,
                    evidence.map_or(0, |evidence| evidence.confidence),
                ),
            }
        } else {
            (
                summary.badge,
                evidence.map_or(0, |evidence| evidence.confidence),
            )
        };
        Self {
            observation: RunObservation {
                created_sequence: agent.created_sequence,
                pane: agent.location.as_ref().map(|loc| loc.pane_id),
                navigable: agent.navigable,
                eligible: agent.pane_present && !agent.retire,
                ended: agent.ended,
            },
            display: PresentedRun {
                key: Some(key.into()),
                availability: availability as i32,
                last_badge,
                prompt_observation: agent.prompt_observation,
                prompt_observed_unix_ms: summary.prompt_observed_unix_ms,
                provider: summary.provider,
                confidence,
                collection: summary.collection,
                pending_requests: summary.pending_requests,
                unverified_requests: summary.unverified_requests,
                last_response_unix_ms: summary.response_observed_unix_ms,
                last_observed_unix_ms: agent.max_evidence_observed_unix_ms,
                provider_id: summary.provider_id.clone(),
                session_title: agent.session_title.clone(),
                program_status: if agent.navigable && agent.pane_present {
                    agent.program_status.clone()
                } else {
                    None
                },
                ..Default::default()
            },
            retire: agent.retire,
            latest_alert: None,
            latest_result: None,
            latest_unlinked_input: None,
        }
    }
}

impl From<RunKey> for PresentedRunKey {
    fn from(key: RunKey) -> Self {
        Self {
            host_id: key.host.to_string(),
            remote_epoch: key.epoch.to_string(),
            agent_run_id: key.run.to_string(),
        }
    }
}

impl TryFrom<&PresentedRunKey> for RunKey {
    type Error = ProtocolFault;

    fn try_from(key: &PresentedRunKey) -> Result<Self, Self::Error> {
        Ok(Self {
            host: parse_id(&key.host_id)?,
            epoch: parse_id(&key.remote_epoch)?,
            run: parse_id(&key.agent_run_id)?,
        })
    }
}

pub(crate) fn parse_id(value: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(invalid)
}

pub(crate) fn invalid() -> ProtocolFault {
    ProtocolFault::new(
        "InvalidMessage",
        "invalid companion request or remote identity",
    )
}
