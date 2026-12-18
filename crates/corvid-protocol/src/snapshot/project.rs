use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::ProtocolFault;
use crate::snapshot::SynchronizedSnapshot;
use crate::wire::layout_node_state::Body as NodeBody;
use crate::wire::snapshot_entity::Body;
use crate::wire::{
    ExecutionContext, ProgramResumeInfo, ProgramStatus, ReportedDirectory, SnapshotEntity, UserVar,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedLocation {
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedAttention {
    pub terminal_id: Uuid,
    pub attention_id: String,
    pub reason: i32,
    pub created_unix_ms: u64,
    pub acknowledged_unix_ms: Option<u64>,
    pub app_id: Option<String>,
    pub session_title: Option<String>,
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
    pub program_observed_unix_ms: Option<u64>,
    pub response_observed_unix_ms: Option<u64>,
    pub response_pending: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotProjection {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub sequence: u64,
    pub panes: BTreeSet<Uuid>,
    pub pane_titles: BTreeMap<Uuid, String>,
    pub terminals: BTreeMap<Uuid, ProjectedTerminal>,
    pub attention: Vec<ProjectedAttention>,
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
    let mut terminal_meta: BTreeMap<Uuid, (Option<Uuid>, Option<String>)> = BTreeMap::new();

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
                            pane_locations.insert(pane_id, location);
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
                let app_id = terminal
                    .program_status
                    .as_ref()
                    .and_then(|status| normalize_app_id(&status.app));
                let pane_id = terminal
                    .location
                    .as_ref()
                    .map(|loc| parse_id(&loc.pane_id))
                    .transpose()?;
                terminal_meta.insert(terminal_id, (pane_id, app_id));
                if let Some(loc) = &terminal.location
                    && let Some(pane_id) = pane_id
                {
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
                            is_live: terminal.exit_status.is_none(),
                            program_status: terminal.program_status.clone(),
                            program_resume: terminal.program_resume.clone(),
                            reported_directory: terminal.reported_directory.clone(),
                            execution_context: terminal.execution_context.clone(),
                            user_vars: terminal.user_vars.clone(),
                            program_observed_unix_ms: terminal.program_observed_unix_ms,
                            response_observed_unix_ms: terminal.response_observed_unix_ms,
                            response_pending: terminal.response_pending,
                        },
                    );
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
                    program_observed_unix_ms: None,
                    response_observed_unix_ms: None,
                    response_pending: false,
                },
            );
        }
    }

    let mut attention = Vec::new();
    for entry in entities {
        if let Some(Body::Attention(alert)) = &entry.body {
            let terminal_id = parse_id(&alert.terminal_id)?;
            let Some((pane_id, app_id)) = terminal_meta.get(&terminal_id) else {
                continue;
            };
            let session_title = pane_id.and_then(|pane| pane_titles.get(&pane).cloned());
            attention.push(ProjectedAttention {
                terminal_id,
                attention_id: alert.attention_id.clone(),
                reason: alert.reason,
                created_unix_ms: alert.created_unix_ms,
                acknowledged_unix_ms: alert.acknowledged_unix_ms,
                app_id: app_id.clone(),
                session_title,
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
        attention,
    })
}

fn normalize_app_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    (!normalized.is_empty()
        && normalized.len() <= 64
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'))
    .then_some(normalized)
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
        AttentionReason, AttentionState, LayoutNodeState, ProgramPhase, ProgramStatus, TabState,
        TerminalState, ViewSelection, WorkspaceState,
    };

    #[test]
    fn projects_workspace_titles_program_status_and_attention() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab1 = Uuid::new_v4();
        let tab2 = Uuid::new_v4();
        let pane1 = Uuid::new_v4();
        let pane2 = Uuid::new_v4();
        let term1 = Uuid::new_v4();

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
                    location: Some(ViewSelection {
                        workspace_id: ws_id.to_string(),
                        tab_id: tab1.to_string(),
                        pane_id: pane1.to_string(),
                    }),
                    program_status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "claude".into(),
                        title: "working".into(),
                        ..Default::default()
                    }),
                    program_observed_unix_ms: Some(100),
                    response_observed_unix_ms: Some(200),
                    response_pending: true,
                    ..Default::default()
                })),
            },
            SnapshotEntity {
                body: Some(Body::Attention(AttentionState {
                    terminal_id: term1.to_string(),
                    attention_id: "att-1".into(),
                    reason: AttentionReason::Input as i32,
                    created_unix_ms: 100,
                    acknowledged_unix_ms: None,
                })),
            },
            SnapshotEntity {
                body: Some(Body::Attention(AttentionState {
                    terminal_id: term1.to_string(),
                    attention_id: "att-2".into(),
                    reason: AttentionReason::Response as i32,
                    created_unix_ms: 200,
                    acknowledged_unix_ms: Some(210),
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
        let term = &projected.terminals[&pane1];
        assert_eq!(
            term.program_status.as_ref().map(|s| s.title.as_str()),
            Some("working")
        );
        assert_eq!(term.program_observed_unix_ms, Some(100));
        assert_eq!(term.response_observed_unix_ms, Some(200));
        assert!(term.response_pending);
        assert_eq!(projected.attention.len(), 2);
        assert_eq!(projected.attention[0].app_id.as_deref(), Some("claude"));
        assert_eq!(
            projected.attention[0].session_title.as_deref(),
            Some("Pinned Tab")
        );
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
                                    arg_count: 3,
                                    osc_7577: true,
                                }),
                                saved_snapshot_unix_secs: None,
                                body: Some(NodeBody::PaneId(empty_resumable_pane.to_string())),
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

    #[test]
    fn projects_abnormal_exit_terminal_as_not_live() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let term_id = Uuid::new_v4();
        let entities = vec![
            SnapshotEntity {
                body: Some(Body::Workspace(WorkspaceState {
                    workspace_id: ws_id.to_string(),
                    label: "Main".into(),
                    tabs: vec![TabState {
                        tab_id: tab_id.to_string(),
                        label: "Agent".into(),
                        nodes: vec![LayoutNodeState {
                            title: "Claude".into(),
                            body: Some(NodeBody::PaneId(pane_id.to_string())),
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                        }],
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
                        pane_id: pane_id.to_string(),
                    }),
                    exit_status: Some(crate::wire::TerminalExitStatus {
                        exit_code: 1,
                        signal: None,
                    }),
                    ..Default::default()
                })),
            },
        ];

        let projected = project_entities(host, epoch, 8, &entities).unwrap();
        let terminal = &projected.terminals[&pane_id];
        assert!(!terminal.is_live);
        assert_eq!(terminal.terminal_id, Some(term_id));
    }
}
