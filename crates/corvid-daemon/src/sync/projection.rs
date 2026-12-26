use corvid_core::layout::{Axis, Layout, Location, Node};
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::snapshot_entity::Body;
use corvid_protocol::wire::{
    LayoutNodeState, SnapshotEntity, SplitAxis, SplitState, TabState, ViewSelection, WorkspaceState,
};
use uuid::Uuid;

use crate::sync::publication::{Group, Projection};

pub(crate) fn entry(body: Body) -> SnapshotEntity {
    SnapshotEntity { body: Some(body) }
}

#[cfg(test)]
pub(crate) fn layout(layout: &Layout) -> Projection {
    named_layout(layout, &std::collections::HashMap::new())
}

#[cfg(test)]
pub(crate) fn named_layout(
    layout: &Layout,
    titles: &std::collections::HashMap<Uuid, String>,
) -> Projection {
    named_layout_with_resumes(layout, titles, &std::collections::HashMap::new())
}

#[cfg(test)]
pub(crate) fn named_layout_with_resumes(
    layout: &Layout,
    titles: &std::collections::HashMap<Uuid, String>,
    resumes: &std::collections::HashMap<Uuid, corvid_protocol::wire::ProgramResumeInfo>,
) -> Projection {
    named_layout_with_metadata(layout, titles, resumes, &std::collections::HashMap::new())
}

pub(crate) fn named_layout_with_metadata(
    layout: &Layout,
    titles: &std::collections::HashMap<Uuid, String>,
    resumes: &std::collections::HashMap<Uuid, corvid_protocol::wire::ProgramResumeInfo>,
    saved_snapshots: &std::collections::HashMap<Uuid, u64>,
) -> Projection {
    let workspaces = layout
        .workspaces
        .iter()
        .map(|workspace| {
            let tabs = workspace
                .tabs
                .iter()
                .enumerate()
                .map(|(index, tab)| {
                    let mut nodes = Vec::new();
                    flatten(
                        &tab.root,
                        &mut nodes,
                        titles,
                        resumes,
                        saved_snapshots,
                        &mut 0,
                    );
                    TabState {
                        tab_id: tab.id.to_string(),
                        label: tab.display_name(index, titles),
                        manual_name: tab.manual_name.clone(),
                        nodes,
                    }
                })
                .collect();
            entry(Body::Workspace(WorkspaceState {
                workspace_id: workspace.id.to_string(),
                label: workspace.label.clone(),
                tabs,
            }))
        })
        .collect();
    (Group::Layout, workspaces)
}

fn flatten(
    node: &Node,
    nodes: &mut Vec<LayoutNodeState>,
    titles: &std::collections::HashMap<Uuid, String>,
    resumes: &std::collections::HashMap<Uuid, corvid_protocol::wire::ProgramResumeInfo>,
    saved_snapshots: &std::collections::HashMap<Uuid, u64>,
    ordinal: &mut usize,
) -> u32 {
    let index = nodes.len();
    nodes.push(LayoutNodeState::default());
    let body = match node {
        Node::Pane { id, content, .. } => {
            nodes[index].title =
                corvid_core::layout::pane_name_with_content(*id, *ordinal, content, titles);
            match content {
                corvid_core::layout::PaneContent::Terminal => {
                    nodes[index].resume_info = resumes.get(id).cloned();
                    nodes[index].saved_snapshot_unix_secs = saved_snapshots.get(id).copied();
                    nodes[index].plugin_pane = None;
                }
                corvid_core::layout::PaneContent::Plugin(spec) => {
                    nodes[index].resume_info = None;
                    nodes[index].saved_snapshot_unix_secs = None;
                    nodes[index].plugin_pane = Some(corvid_protocol::wire::PluginPaneState {
                        plugin_id: spec.plugin_id.clone(),
                        view_kind: spec.view_kind.clone(),
                        state_json: spec.state_json.clone(),
                        status_summary: spec.status_summary.clone(),
                    });
                }
            }
            *ordinal += 1;
            NodeBody::PaneId(id.to_string())
        }
        Node::Split { axis, children } => {
            let axis = match axis {
                Axis::Horizontal => SplitAxis::Horizontal,
                Axis::Vertical => SplitAxis::Vertical,
            };
            let children = children
                .iter()
                .map(|child| flatten(child, nodes, titles, resumes, saved_snapshots, ordinal))
                .collect();
            NodeBody::Split(SplitState {
                axis: axis as i32,
                children,
            })
        }
    };
    nodes[index].body = Some(body);
    index as u32
}

pub(crate) fn selection(location: Location) -> ViewSelection {
    ViewSelection {
        workspace_id: location.workspace.to_string(),
        tab_id: location.tab.to_string(),
        pane_id: location.pane.to_string(),
    }
}
