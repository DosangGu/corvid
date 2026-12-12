use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::ProtocolFault;
use crate::snapshot::SynchronizedSnapshot;
use crate::wire::layout_node_state::Body as NodeBody;
use crate::wire::snapshot_entity::Body;
use crate::wire::{
    AgentBadge, AgentEndReason, AgentInfo, AgentLifecycle, AgentProcessState, AttentionReason,
    EvidenceConfidence, EvidenceState, ExecutionContext, InputRequestStatus, ProgramResumeInfo,
    ProgramStatus, ReportedDirectory, RequestState, SnapshotEntity, UserVar,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedLocation {
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedAgent {
    pub agent_run_id: Uuid,
    pub terminal_id: Uuid,
    pub location: Option<ProjectedLocation>,
    pub pane_present: bool,
    pub session_title: Option<String>,
    pub program_status: Option<ProgramStatus>,
    pub program_resume: Option<ProgramResumeInfo>,
    pub activity_observed_unix_ms: Option<u64>,
    pub max_evidence_observed_unix_ms: Option<u64>,
    pub created_sequence: Option<u64>,
    pub summary: AgentInfo,
    pub lifecycle: i32,
    pub activity: i32,
    pub prompt_observation: i32,
    pub activity_evidence: Option<EvidenceState>,
    pub response_evidence: Option<EvidenceState>,
    pub ended: bool,
    pub navigable: bool,
    pub retire: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedAttention {
    pub agent_run_id: Uuid,
    pub attention_id: String,
    pub reason: i32,
    pub created_unix_ms: u64,
    pub acknowledged_unix_ms: Option<u64>,
    pub request_id: Option<String>,
    pub request_status: Option<i32>,
    pub request_kind: Option<i32>,
    pub request_pending_confirmed: bool,
    pub provider: i32,
    pub provider_id: Option<String>,
    pub session_title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedRequestEvidence {
    pub agent_run_id: Uuid,
    pub pending_confirmed: bool,
    pub observed_unix_ms: u64,
    pub confidence: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedTerminal {
    pub location: ProjectedLocation,
    pub terminal_id: Option<Uuid>,
    pub pane_title: Option<String>,
    pub is_live: bool,
    pub program_status: Option<ProgramStatus>,
    pub program_resume: Option<ProgramResumeInfo>,
    pub reported_directory: Option<ReportedDirectory>,
    pub execution_context: Option<ExecutionContext>,
    pub user_vars: Vec<UserVar>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotProjection {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub sequence: u64,
    pub panes: BTreeSet<Uuid>,
    pub pane_titles: BTreeMap<Uuid, String>,
    pub terminals: BTreeMap<Uuid, ProjectedTerminal>,
    pub agents: BTreeMap<Uuid, ProjectedAgent>,
    pub attention: Vec<ProjectedAttention>,
    pub requests: Vec<ProjectedRequestEvidence>,
}

impl SnapshotProjection {
    /// Returns the winning `agent_run_id` for each layout pane that has at
    /// least one eligible (`navigable`, `pane_present`, not `retire`) run.
    pub fn pane_winners(&self) -> BTreeMap<Uuid, Uuid> {
        type PaneRank = (bool, bool, bool, u64, Uuid);
        let mut winners: BTreeMap<Uuid, (Uuid, PaneRank)> = BTreeMap::new();
        for (&run_id, agent) in &self.agents {
            if agent.pane_present
                && !agent.retire
                && let Some(loc) = &agent.location
            {
                let rank = (
                    agent.navigable,
                    !agent.ended,
                    agent.summary.badge != AgentBadge::Unknown as i32,
                    agent.created_sequence.unwrap_or(0),
                    run_id,
                );
                winners
                    .entry(loc.pane_id)
                    .and_modify(|current| {
                        if rank > current.1 {
                            *current = (run_id, rank);
                        }
                    })
                    .or_insert((run_id, rank));
            }
        }
        winners
            .into_iter()
            .map(|(pane_id, (run_id, _))| (pane_id, run_id))
            .collect()
    }
}

pub fn project_snapshot(cache: &SynchronizedSnapshot) -> Result<SnapshotProjection, ProtocolFault> {
    let host_id = parse_id(&cache.session().host_id)?;
    let epoch = parse_id(&cache.session().server_epoch)?;
    let snapshot = cache.snapshot();
    project_entities(host_id, epoch, snapshot.sequence(), snapshot.entities())
}

pub fn project_entities<'a>(
    host_id: Uuid,
    epoch: Uuid,
    sequence: u64,
    entities: impl IntoIterator<Item = &'a SnapshotEntity>,
) -> Result<SnapshotProjection, ProtocolFault> {
    let entities: Vec<&'a SnapshotEntity> = entities.into_iter().collect();
    let mut panes = BTreeSet::new();
    let mut pane_titles = BTreeMap::new();
    let mut pane_locations: BTreeMap<Uuid, ProjectedLocation> = BTreeMap::new();
    let mut persisted_resumes: BTreeMap<Uuid, ProgramResumeInfo> = BTreeMap::new();
    let mut terminals: BTreeMap<Uuid, ProjectedTerminal> = BTreeMap::new();
    let mut program_statuses = BTreeMap::new();
    let mut program_resumes = BTreeMap::new();
    let mut raw_agents = Vec::new();
    let mut raw_requests: BTreeMap<(&str, &str), &RequestState> = BTreeMap::new();
    let mut requests = Vec::new();

    for entry in &entities {
        match &entry.body {
            Some(Body::Workspace(workspace)) => {
                let workspace_id = parse_id(&workspace.workspace_id)?;
                for tab in &workspace.tabs {
                    let tab_id = parse_id(&tab.tab_id)?;
                    for node in &tab.nodes {
                        if let Some(NodeBody::PaneId(pane)) = &node.body {
                            let pane_id = parse_id(pane)?;
                            panes.insert(pane_id);
                            let location = ProjectedLocation {
                                workspace_id,
                                tab_id,
                                pane_id,
                            };
                            pane_locations.insert(pane_id, location.clone());
                            let title = if tab.nodes.len() == 1 {
                                tab.manual_name.as_deref().unwrap_or(&node.title)
                            } else {
                                &node.title
                            };
                            let trimmed = title.trim();
                            let pane_title = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                            if let Some(pane_title) = &pane_title {
                                pane_titles.insert(pane_id, pane_title.clone());
                            }
                            if let Some(resume_info) = &node.resume_info {
                                persisted_resumes.insert(pane_id, resume_info.clone());
                            }
                        }
                    }
                }
            }
            Some(Body::Terminal(terminal)) => {
                let terminal_id = parse_id(&terminal.terminal_id)?;
                if let Some(status) = &terminal.program_status {
                    program_statuses.insert(terminal.terminal_id.as_str(), status.clone());
                }
                if let Some(resume_info) = &terminal.program_resume {
                    program_resumes.insert(terminal.terminal_id.as_str(), resume_info.clone());
                }
                if let Some(loc) = &terminal.location {
                    let pane_id = parse_id(&loc.pane_id)?;
                    let location = ProjectedLocation {
                        workspace_id: parse_id(&loc.workspace_id)?,
                        tab_id: parse_id(&loc.tab_id)?,
                        pane_id,
                    };
                    terminals.insert(
                        pane_id,
                        ProjectedTerminal {
                            location,
                            terminal_id: Some(terminal_id),
                            pane_title: None,
                            is_live: true,
                            program_status: terminal.program_status.clone(),
                            program_resume: terminal.program_resume.clone(),
                            reported_directory: terminal.reported_directory.clone(),
                            execution_context: terminal.execution_context.clone(),
                            user_vars: terminal.user_vars.clone(),
                        },
                    );
                }
            }
            Some(Body::Agent(agent)) if agent.parent_run_id.is_none() => {
                raw_agents.push(agent);
            }
            Some(Body::Request(request)) => {
                raw_requests.insert(
                    (request.agent_run_id.as_str(), request.request_id.as_str()),
                    request,
                );
                if let Some(evidence) = &request.evidence {
                    requests.push(ProjectedRequestEvidence {
                        agent_run_id: parse_id(&request.agent_run_id)?,
                        pending_confirmed: is_pending_confirmed(request),
                        observed_unix_ms: evidence.observed_unix_ms,
                        confidence: evidence.confidence,
                    });
                }
            }
            _ => {}
        }
    }

    // Merge persisted pane resume metadata and pane titles into `terminals`,
    // including empty panes that hold a persisted resume after restart/reboot.
    for (&pane_id, terminal) in &mut terminals {
        terminal.pane_title = pane_titles.get(&pane_id).cloned();
        if terminal.program_resume.is_none() {
            terminal.program_resume = persisted_resumes.get(&pane_id).cloned();
        }
    }
    for (pane_id, resume_info) in persisted_resumes {
        if !terminals.contains_key(&pane_id)
            && let Some(location) = pane_locations.get(&pane_id).cloned()
        {
            terminals.insert(
                pane_id,
                ProjectedTerminal {
                    location,
                    terminal_id: None,
                    pane_title: pane_titles.get(&pane_id).cloned(),
                    is_live: false,
                    program_status: None,
                    program_resume: Some(resume_info),
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                },
            );
        }
    }

    let mut agents = BTreeMap::new();
    for agent in raw_agents {
        let summary = agent.summary.as_ref().ok_or_else(invalid)?.clone();
        let agent_run_id = parse_id(&summary.agent_run_id)?;
        let terminal_id = parse_id(&summary.terminal_id)?;
        let location = match &summary.location {
            Some(loc) => Some(ProjectedLocation {
                workspace_id: parse_id(&loc.workspace_id)?,
                tab_id: parse_id(&loc.tab_id)?,
                pane_id: parse_id(&loc.pane_id)?,
            }),
            None => None,
        };
        let pane_present = location
            .as_ref()
            .is_some_and(|loc| panes.contains(&loc.pane_id));
        let session_title = location
            .as_ref()
            .and_then(|loc| pane_titles.get(&loc.pane_id).cloned());
        let program_status = program_statuses.get(summary.terminal_id.as_str()).cloned();
        let program_resume = program_resumes
            .get(summary.terminal_id.as_str())
            .cloned()
            .or_else(|| {
                location
                    .as_ref()
                    .and_then(|loc| terminals.get(&loc.pane_id))
                    .and_then(|term| term.program_resume.clone())
            });
        let activity_observed_unix_ms = agent
            .activity_evidence
            .as_ref()
            .map(|ev| ev.observed_unix_ms)
            .filter(|ms| *ms != 0);
        let max_evidence_observed_unix_ms = [
            &agent.lifecycle_evidence,
            &agent.process_evidence,
            &agent.activity_evidence,
            &agent.collection_evidence,
            &agent.response_evidence,
        ]
        .into_iter()
        .filter_map(|item| item.as_ref().map(|ev| ev.observed_unix_ms))
        .max()
        .filter(|ms| *ms != 0);

        let process_exited = summary.process == AgentProcessState::Exited as i32;
        let context_replaced = summary.end_reason == AgentEndReason::ContextReplaced as i32;
        let ended = agent.lifecycle == AgentLifecycle::Ended as i32 || process_exited;
        let navigable = summary.terminal_available && !ended;
        let retire = process_exited || context_replaced;

        agents.insert(
            agent_run_id,
            ProjectedAgent {
                agent_run_id,
                terminal_id,
                location,
                pane_present,
                session_title,
                program_status,
                program_resume,
                activity_observed_unix_ms,
                max_evidence_observed_unix_ms,
                created_sequence: agent.created_sequence,
                summary,
                lifecycle: agent.lifecycle,
                activity: agent.activity,
                prompt_observation: agent.prompt_observation,
                activity_evidence: agent.activity_evidence.clone(),
                response_evidence: agent.response_evidence.clone(),
                ended,
                navigable,
                retire,
            },
        );
    }

    let mut attention = Vec::new();
    for entry in entities {
        if let Some(Body::Attention(alert)) = &entry.body {
            let agent_run_id = parse_id(&alert.agent_run_id)?;
            let Some(agent) = agents.get(&agent_run_id) else {
                continue;
            };
            let request = alert
                .request_id
                .as_deref()
                .and_then(|id| raw_requests.get(&(alert.agent_run_id.as_str(), id)));
            attention.push(ProjectedAttention {
                agent_run_id,
                attention_id: alert.attention_id.clone(),
                reason: alert.reason,
                created_unix_ms: alert.created_unix_ms,
                acknowledged_unix_ms: alert.acknowledged_unix_ms,
                request_id: alert.request_id.clone(),
                request_status: request.map(|req| req.status),
                request_kind: request.map(|req| req.kind),
                request_pending_confirmed: request.is_some_and(|req| is_pending_confirmed(req)),
                provider: agent.summary.provider,
                provider_id: agent.summary.provider_id.clone(),
                session_title: agent.session_title.clone(),
            });
        }
    }

    Ok(SnapshotProjection {
        host_id,
        epoch,
        sequence,
        panes,
        pane_titles,
        terminals,
        agents,
        attention,
        requests,
    })
}

pub fn is_pending_confirmed(request: &RequestState) -> bool {
    request.status == InputRequestStatus::Pending as i32
        && request
            .evidence
            .as_ref()
            .is_some_and(|evidence| evidence.confidence == EvidenceConfidence::Confirmed as i32)
}

pub fn is_attention_unlinked_input(alert: &ProjectedAttention, last_badge: i32) -> bool {
    alert.reason == AttentionReason::Input as i32
        && alert.request_id.is_none()
        && last_badge == AgentBadge::NeedsInput as i32
        && alert.created_unix_ms != 0
}

fn parse_id(raw: &str) -> Result<Uuid, ProtocolFault> {
    Uuid::parse_str(raw).map_err(|_| invalid())
}

fn invalid() -> ProtocolFault {
    ProtocolFault::new(
        "InvalidMessage",
        "snapshot contains invalid entity identifiers",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{
        AgentState, AttentionState, LayoutNodeState, ProgramStatus, TabState, TerminalState,
        ViewSelection, WorkspaceState,
    };

    #[test]
    fn projects_workspace_titles_program_status_pane_winners_and_attention() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab1 = Uuid::new_v4();
        let tab2 = Uuid::new_v4();
        let pane1 = Uuid::new_v4();
        let pane2 = Uuid::new_v4();
        let term1 = Uuid::new_v4();
        let term2 = Uuid::new_v4();
        let run_old = Uuid::new_v4();
        let run_new = Uuid::new_v4();

        let entities = vec![
            SnapshotEntity {
                body: Some(Body::Workspace(WorkspaceState {
                    workspace_id: ws_id.to_string(),
                    label: "ws".into(),
                    tabs: vec![
                        TabState {
                            tab_id: tab1.to_string(),
                            manual_name: Some("  Pinned Tab  ".into()),
                            nodes: vec![LayoutNodeState {
                                title: "inner".into(),
                                body: Some(NodeBody::PaneId(pane1.to_string())),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        TabState {
                            tab_id: tab2.to_string(),
                            manual_name: Some("ignored-multi".into()),
                            nodes: vec![
                                LayoutNodeState {
                                    title: " Split A ".into(),
                                    body: Some(NodeBody::PaneId(pane2.to_string())),
                                    ..Default::default()
                                },
                                LayoutNodeState {
                                    title: "Split B".into(),
                                    body: Some(NodeBody::PaneId(Uuid::new_v4().to_string())),
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        },
                    ],
                })),
            },
            SnapshotEntity {
                body: Some(Body::Terminal(TerminalState {
                    terminal_id: term1.to_string(),
                    program_status: Some(ProgramStatus {
                        title: "working".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(Body::Agent(Box::new(AgentState {
                    created_sequence: Some(1),
                    lifecycle: AgentLifecycle::Live as i32,
                    summary: Some(AgentInfo {
                        agent_run_id: run_old.to_string(),
                        terminal_id: term1.to_string(),
                        terminal_available: true,
                        badge: AgentBadge::Ready as i32,
                        location: Some(ViewSelection {
                            workspace_id: ws_id.to_string(),
                            tab_id: tab1.to_string(),
                            pane_id: pane1.to_string(),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
            },
            SnapshotEntity {
                body: Some(Body::Agent(Box::new(AgentState {
                    created_sequence: Some(2),
                    lifecycle: AgentLifecycle::Live as i32,
                    summary: Some(AgentInfo {
                        agent_run_id: run_new.to_string(),
                        terminal_id: term2.to_string(),
                        terminal_available: true,
                        badge: AgentBadge::Working as i32,
                        location: Some(ViewSelection {
                            workspace_id: ws_id.to_string(),
                            tab_id: tab1.to_string(),
                            pane_id: pane1.to_string(),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))),
            },
            SnapshotEntity {
                body: Some(Body::Attention(AttentionState {
                    agent_run_id: run_old.to_string(),
                    attention_id: "att-1".into(),
                    reason: AttentionReason::Input as i32,
                    created_unix_ms: 100,
                    acknowledged_unix_ms: None,
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(Body::Attention(AttentionState {
                    agent_run_id: run_old.to_string(),
                    attention_id: "att-2".into(),
                    reason: AttentionReason::Response as i32,
                    created_unix_ms: 200,
                    acknowledged_unix_ms: Some(210),
                    ..Default::default()
                })),
            },
        ];

        let projected = project_entities(host, epoch, 42, &entities).unwrap();
        assert_eq!(
            projected.pane_titles.get(&pane1).map(String::as_str),
            Some("Pinned Tab")
        );
        assert_eq!(
            projected.pane_titles.get(&pane2).map(String::as_str),
            Some("Split A")
        );
        assert_eq!(
            projected.agents[&run_old]
                .program_status
                .as_ref()
                .map(|s| s.title.as_str()),
            Some("working")
        );
        assert_eq!(projected.pane_winners().get(&pane1), Some(&run_new));
        assert_eq!(projected.attention.len(), 2);
        assert!(projected.attention[0].acknowledged_unix_ms.is_none());
        assert_eq!(projected.attention[1].acknowledged_unix_ms, Some(210));
    }

    #[test]
    fn projects_live_terminals_and_empty_resumable_panes() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let live_pane = Uuid::new_v4();
        let empty_resumable_pane = Uuid::new_v4();
        let plain_empty_pane = Uuid::new_v4();
        let term_id = Uuid::new_v4();

        let entities = vec![
            SnapshotEntity {
                body: Some(Body::Workspace(WorkspaceState {
                    workspace_id: ws_id.to_string(),
                    label: "ws".into(),
                    tabs: vec![TabState {
                        tab_id: tab_id.to_string(),
                        nodes: vec![
                            LayoutNodeState {
                                title: "Live".into(),
                                body: Some(NodeBody::PaneId(live_pane.to_string())),
                                ..Default::default()
                            },
                            LayoutNodeState {
                                title: "Saved Agent".into(),
                                resume_info: Some(ProgramResumeInfo {
                                    program: "claude".into(),
                                    cwd: Some("/tmp/repo".into()),
                                    reported_unix_secs: 1_795_543_200,
                                    provider_id: Some("claude".into()),
                                    arg_count: 3,
                                    osc_7577: true,
                                }),
                                body: Some(NodeBody::PaneId(empty_resumable_pane.to_string())),
                                ..Default::default()
                            },
                            LayoutNodeState {
                                title: "Empty".into(),
                                body: Some(NodeBody::PaneId(plain_empty_pane.to_string())),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }],
                })),
            },
            SnapshotEntity {
                body: Some(Body::Terminal(TerminalState {
                    terminal_id: term_id.to_string(),
                    location: Some(ViewSelection {
                        workspace_id: ws_id.to_string(),
                        tab_id: tab_id.to_string(),
                        pane_id: live_pane.to_string(),
                    }),
                    program_resume: Some(ProgramResumeInfo {
                        program: "pi".into(),
                        cwd: Some("/tmp/pi".into()),
                        reported_unix_secs: 1_795_543_210,
                        provider_id: None,
                        arg_count: 2,
                        osc_7577: true,
                    }),
                    user_vars: vec![UserVar {
                        key: "branch".into(),
                        value: "main".into(),
                    }],
                    ..Default::default()
                })),
            },
        ];

        let projected = project_entities(host, epoch, 7, &entities).unwrap();
        assert_eq!(projected.terminals.len(), 2);
        assert!(!projected.terminals.contains_key(&plain_empty_pane));

        let live = &projected.terminals[&live_pane];
        assert!(live.is_live);
        assert_eq!(live.terminal_id, Some(term_id));
        assert_eq!(live.pane_title.as_deref(), Some("Live"));
        assert_eq!(
            live.program_resume.as_ref().map(|r| r.program.as_str()),
            Some("pi")
        );
        assert_eq!(live.user_vars.len(), 1);

        let saved = &projected.terminals[&empty_resumable_pane];
        assert!(!saved.is_live);
        assert_eq!(saved.terminal_id, None);
        assert_eq!(saved.pane_title.as_deref(), Some("Saved Agent"));
        assert_eq!(
            saved.program_resume.as_ref().map(|r| r.program.as_str()),
            Some("claude")
        );
    }
}
