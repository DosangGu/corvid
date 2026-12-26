use std::collections::HashMap;

use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{LayoutNodeState, PluginPaneState, SplitAxis, SplitState, TabStep};

use super::pty::DirectPane;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DirectPluginPane {
    pub(super) plugin_id: String,
    pub(super) view_kind: String,
    pub(super) title: String,
    pub(super) state_json: Option<String>,
    pub(super) status_summary: Option<String>,
}

#[derive(Clone)]
pub(super) enum DirectLayout {
    Leaf {
        pane_id: String,
    },
    Split {
        axis: SplitAxis,
        children: Vec<DirectLayout>,
    },
}

impl DirectLayout {
    pub(super) fn contains(&self, target: &str) -> bool {
        match self {
            Self::Leaf { pane_id } => pane_id == target,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(target)),
        }
    }

    pub(super) fn first_pane(&self) -> Option<&str> {
        match self {
            Self::Leaf { pane_id } => Some(pane_id.as_str()),
            Self::Split { children, .. } => children.iter().find_map(Self::first_pane),
        }
    }

    #[allow(dead_code)]
    pub(super) fn split_pane(
        &mut self,
        target: &str,
        axis: SplitAxis,
        new_pane_id: String,
    ) -> bool {
        self.split_pane_ordered(target, axis, new_pane_id, false)
    }

    pub(super) fn split_pane_ordered(
        &mut self,
        target: &str,
        axis: SplitAxis,
        new_pane_id: String,
        before: bool,
    ) -> bool {
        match self {
            Self::Leaf { pane_id } if pane_id == target => {
                let existing = Self::Leaf {
                    pane_id: pane_id.clone(),
                };
                let added = Self::Leaf {
                    pane_id: new_pane_id,
                };
                let children = if before {
                    vec![added, existing]
                } else {
                    vec![existing, added]
                };
                *self = Self::Split { axis, children };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split {
                axis: current_axis,
                children,
            } => {
                if *current_axis == axis
                    && let Some(pos) = children
                        .iter()
                        .position(|c| matches!(c, Self::Leaf { pane_id } if pane_id == target))
                {
                    let insert_at = if before { pos } else { pos + 1 };
                    children.insert(
                        insert_at,
                        Self::Leaf {
                            pane_id: new_pane_id,
                        },
                    );
                    return true;
                }
                for child in children {
                    if child.split_pane_ordered(target, axis, new_pane_id.clone(), before) {
                        return true;
                    }
                }
                false
            }
        }
    }

    pub(super) fn remove_pane(&mut self, target: &str) -> bool {
        let Self::Split { children, .. } = self else {
            return matches!(self, Self::Leaf { pane_id } if pane_id == target);
        };
        let mut index = 0;
        while index < children.len() {
            if children[index].remove_pane(target) {
                if matches!(&children[index], Self::Leaf { pane_id } if pane_id == target) {
                    children.remove(index);
                } else if let Self::Split {
                    children: nested, ..
                } = &mut children[index]
                    && nested.is_empty()
                {
                    children.remove(index);
                }
                break;
            }
            index += 1;
        }
        if children.len() == 1 {
            *self = children.remove(0);
            return false;
        }
        children.is_empty()
    }

    pub(super) fn to_wire(
        &self,
        panes: &HashMap<String, DirectPane>,
        plugin_panes: &HashMap<String, DirectPluginPane>,
        nodes: &mut Vec<LayoutNodeState>,
    ) -> u32 {
        let index = nodes.len() as u32;
        match self {
            Self::Leaf { pane_id } => {
                if let Some(plugin) = plugin_panes.get(pane_id) {
                    let title = if plugin.title.is_empty() {
                        plugin.view_kind.clone()
                    } else {
                        plugin.title.clone()
                    };
                    nodes.push(LayoutNodeState {
                        title,
                        body: Some(NodeBody::PaneId(pane_id.clone())),
                        resume_info: None,
                        saved_snapshot_unix_secs: None,
                        plugin_pane: Some(PluginPaneState {
                            plugin_id: plugin.plugin_id.clone(),
                            view_kind: plugin.view_kind.clone(),
                            state_json: plugin.state_json.clone(),
                            status_summary: plugin.status_summary.clone(),
                        }),
                    });
                } else {
                    let title = panes
                        .get(pane_id)
                        .map_or_else(|| "Shell".to_owned(), |pane| pane.title.clone());
                    nodes.push(LayoutNodeState {
                        title,
                        body: Some(NodeBody::PaneId(pane_id.clone())),
                        resume_info: None,
                        saved_snapshot_unix_secs: None,
                        plugin_pane: None,
                    });
                }
            }
            Self::Split { axis, children } => {
                nodes.push(LayoutNodeState::default());
                let mut child_indices = Vec::with_capacity(children.len());
                for child in children {
                    child_indices.push(child.to_wire(panes, plugin_panes, nodes));
                }
                nodes[index as usize] = LayoutNodeState {
                    title: String::new(),
                    body: Some(NodeBody::Split(SplitState {
                        axis: *axis as i32,
                        children: child_indices,
                    })),
                    resume_info: None,
                    saved_snapshot_unix_secs: None,
                    plugin_pane: None,
                };
            }
        }
        index
    }
}

pub(super) struct DirectTab {
    pub(super) tab_id: String,
    pub(super) label: String,
    pub(super) manual_name: Option<String>,
    pub(super) layout: DirectLayout,
}

pub(super) fn reorder_tabs(
    tabs: &mut Vec<DirectTab>,
    tab_id: &str,
    placement: Option<Placement>,
) -> bool {
    let Some(from) = tabs.iter().position(|tab| tab.tab_id == tab_id) else {
        return false;
    };
    let len = tabs.len();
    let target = match placement {
        Some(Placement::Step(raw_step)) => match TabStep::try_from(raw_step) {
            Ok(TabStep::Left) => from.saturating_sub(1),
            Ok(TabStep::Right) => (from + 1).min(len - 1),
            _ => return false,
        },
        Some(Placement::BeforeTabId(anchor_id)) => {
            let Some(anchor) = tabs.iter().position(|tab| tab.tab_id == anchor_id) else {
                return false;
            };
            if from < anchor {
                anchor.saturating_sub(1)
            } else {
                anchor
            }
        }
        Some(Placement::AfterTabId(anchor_id)) => {
            let Some(anchor) = tabs.iter().position(|tab| tab.tab_id == anchor_id) else {
                return false;
            };
            if from > anchor {
                (anchor + 1).min(len - 1)
            } else {
                anchor
            }
        }
        None => return false,
    };
    if target == from {
        return false;
    }
    let tab = tabs.remove(from);
    tabs.insert(target, tab);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_pane_ordered_places_new_pane_before_target() {
        let mut layout = DirectLayout::Leaf {
            pane_id: "reader".into(),
        };
        assert!(layout.split_pane_ordered("reader", SplitAxis::Horizontal, "agent".into(), true));
        match layout {
            DirectLayout::Split { axis, children } => {
                assert_eq!(axis, SplitAxis::Horizontal);
                assert_eq!(children.len(), 2);
                assert_eq!(children[0].first_pane(), Some("agent"));
                assert_eq!(children[1].first_pane(), Some("reader"));
            }
            _ => panic!("expected split layout"),
        }
    }
}
