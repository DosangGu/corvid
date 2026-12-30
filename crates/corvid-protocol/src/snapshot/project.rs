use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::ProtocolFault;
use crate::snapshot::SynchronizedSnapshot;
use crate::wire::layout_node_state::Body as NodeBody;
use crate::wire::snapshot_entity::Body;
use crate::wire::{
    ExecutionContext, ProgramResumeInfo, ProgramStatus, ReportedDirectory, SnapshotEntity,
    TerminalNotificationObservation, TerminalProcessInfo, UserVar,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedLocation {
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedTerminal {
    pub location: ProjectedLocation,
    pub terminal_id: Option<Uuid>,
    pub workspace_label: Option<String>,
    pub pane_title: Option<String>,
    pub is_live: bool,
    pub program_status: Option<ProgramStatus>,
    pub program_resume: Option<ProgramResumeInfo>,
    pub reported_directory: Option<ReportedDirectory>,
    pub execution_context: Option<ExecutionContext>,
    pub user_vars: Vec<UserVar>,
    pub program_status_observed_unix_ms: Option<u64>,
    pub last_input_unix_ms: Option<u64>,
    pub last_notification: Option<TerminalNotificationObservation>,
    pub process: Option<TerminalProcessInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotProjection {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub sequence: u64,
    pub panes: BTreeSet<Uuid>,
    pub workspace_labels: BTreeMap<Uuid, String>,
    pub pane_titles: BTreeMap<Uuid, String>,
    pub terminals: BTreeMap<Uuid, ProjectedTerminal>,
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
    let mut workspace_labels = BTreeMap::new();
    let mut pane_titles = BTreeMap::new();
    let mut pane_locations: BTreeMap<Uuid, ProjectedLocation> = BTreeMap::new();
    let mut persisted_resumes: BTreeMap<Uuid, ProgramResumeInfo> = BTreeMap::new();
    let mut terminals: BTreeMap<Uuid, ProjectedTerminal> = BTreeMap::new();

    for entry in &entities {
        match &entry.body {
            Some(Body::Workspace(workspace)) => {
                let workspace_id = parse_id(&workspace.workspace_id)?;
                if let Some(label) = sanitize_workspace_label(&workspace.label) {
                    workspace_labels.insert(workspace_id, label);
                }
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
                let pane_id = terminal
                    .location
                    .as_ref()
                    .map(|loc| parse_id(&loc.pane_id))
                    .transpose()?;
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
                            workspace_label: None,
                            pane_title: None,
                            is_live: terminal.exit_status.is_none(),
                            program_status: terminal.program_status.clone(),
                            program_resume: terminal.program_resume.clone(),
                            reported_directory: terminal.reported_directory.clone(),
                            execution_context: terminal.execution_context.clone(),
                            user_vars: terminal.user_vars.clone(),
                            program_status_observed_unix_ms: terminal
                                .program_status_observed_unix_ms,
                            last_input_unix_ms: terminal.last_input_unix_ms,
                            last_notification: terminal.last_notification.clone(),
                            process: terminal.process.clone(),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    // Merge persisted pane resume metadata, workspace labels, and pane titles into
    // `terminals`, including empty panes that hold a persisted resume after restart/reboot.
    for (&pane_id, terminal) in &mut terminals {
        terminal.workspace_label = workspace_labels
            .get(&terminal.location.workspace_id)
            .cloned();
        terminal.pane_title = pane_titles.get(&pane_id).cloned();
        if terminal.program_resume.is_none() {
            terminal.program_resume = persisted_resumes.get(&pane_id).cloned();
        }
    }
    for (pane_id, resume_info) in persisted_resumes {
        if !terminals.contains_key(&pane_id)
            && let Some(location) = pane_locations.get(&pane_id).cloned()
        {
            let workspace_label = workspace_labels.get(&location.workspace_id).cloned();
            terminals.insert(
                pane_id,
                ProjectedTerminal {
                    location,
                    terminal_id: None,
                    workspace_label,
                    pane_title: pane_titles.get(&pane_id).cloned(),
                    is_live: false,
                    program_status: None,
                    program_resume: Some(resume_info),
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: None,
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: None,
                },
            );
        }
    }

    Ok(SnapshotProjection {
        host_id,
        epoch,
        sequence,
        panes,
        workspace_labels,
        pane_titles,
        terminals,
    })
}

const MAX_WORKSPACE_LABEL_BYTES: usize = 128;

fn sanitize_workspace_label(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_WORKSPACE_LABEL_BYTES));
    for ch in raw.chars() {
        if crate::is_unsafe_char(ch) {
            continue;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len().min(MAX_WORKSPACE_LABEL_BYTES));
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > MAX_WORKSPACE_LABEL_BYTES {
            break;
        }
        out.push(ch);
    }
    let out = out.trim_end();
    (!out.is_empty()).then(|| out.to_owned())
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
        LayoutNodeState, ProgramPhase, ProgramStatus, TabState, TerminalNotificationAction,
        TerminalNotificationObservation, TerminalState, ViewSelection, WorkspaceState,
    };

    #[test]
    fn projects_workspace_titles_program_status_and_raw_observations() {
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
                    program_status_observed_unix_ms: Some(100),
                    last_input_unix_ms: Some(200),
                    last_notification: Some(TerminalNotificationObservation {
                        sequence: 3,
                        observed_unix_ms: 150,
                        id: "n-1".into(),
                        title: "Done".into(),
                        body: "Finished".into(),
                        action: TerminalNotificationAction::Show as i32,
                    }),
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
        let term = &projected.terminals[&pane1];
        assert_eq!(
            term.program_status.as_ref().map(|s| s.title.as_str()),
            Some("working")
        );
        assert_eq!(term.program_status_observed_unix_ms, Some(100));
        assert_eq!(term.last_input_unix_ms, Some(200));
        assert_eq!(term.last_notification.as_ref().map(|n| n.sequence), Some(3));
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
                                    source_plugin_id: None,
                                }),
                                saved_snapshot_unix_secs: None,
                                plugin_pane: None,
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
                        source_plugin_id: None,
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
                            plugin_pane: None,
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

    #[test]
    fn sanitizes_and_projects_workspace_label_onto_live_and_empty_terminals() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let live_pane = Uuid::new_v4();
        let empty_pane = Uuid::new_v4();
        let term_id = Uuid::new_v4();

        let dirty_label = format!("  \x1b\u{202e}My\u{0007} Repo {}  ", "é".repeat(80));
        let entities = vec![
            SnapshotEntity {
                body: Some(Body::Workspace(WorkspaceState {
                    workspace_id: ws_id.to_string(),
                    label: dirty_label,
                    tabs: vec![TabState {
                        tab_id: tab_id.to_string(),
                        nodes: vec![
                            LayoutNodeState {
                                title: "Live".into(),
                                body: Some(NodeBody::PaneId(live_pane.to_string())),
                                ..Default::default()
                            },
                            LayoutNodeState {
                                title: "Saved".into(),
                                resume_info: Some(ProgramResumeInfo {
                                    program: "claude".into(),
                                    cwd: None,
                                    reported_unix_secs: 1,
                                    arg_count: 0,
                                    osc_7577: true,
                                    source_plugin_id: None,
                                }),
                                body: Some(NodeBody::PaneId(empty_pane.to_string())),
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
                    ..Default::default()
                })),
            },
        ];

        let projected = project_entities(host, epoch, 9, &entities).unwrap();
        let expected = projected.workspace_labels.get(&ws_id).expect("label kept");
        assert!(expected.starts_with("My Repo "));
        assert!(expected.len() <= MAX_WORKSPACE_LABEL_BYTES);
        assert!(!expected.chars().any(crate::is_unsafe_char));
        assert_eq!(
            projected.terminals[&live_pane].workspace_label.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            projected.terminals[&empty_pane].workspace_label.as_deref(),
            Some(expected.as_str())
        );
    }
}
