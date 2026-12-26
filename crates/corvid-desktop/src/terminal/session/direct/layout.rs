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

    pub(super) fn flip_parent_axis(&mut self, target: &str) -> bool {
        let Self::Split { axis, children } = self else {
            return false;
        };
        if children
            .iter()
            .any(|child| matches!(child, Self::Leaf { pane_id } if pane_id == target))
        {
            *axis = match *axis {
                SplitAxis::Horizontal => SplitAxis::Vertical,
                SplitAxis::Vertical => SplitAxis::Horizontal,
                _ => SplitAxis::Vertical,
            };
            return true;
        }
        children
            .iter_mut()
            .any(|child| child.flip_parent_axis(target))
    }

    fn replace_leaf(&mut self, target: &str, replacement: Self) -> Option<Self> {
        match self {
            Self::Leaf { pane_id } if pane_id == target => {
                Some(std::mem::replace(self, replacement))
            }
            Self::Leaf { .. } => None,
            Self::Split { children, .. } => {
                for child in children {
                    if let Some(old) = child.replace_leaf(target, replacement.clone()) {
                        return Some(old);
                    }
                }
                None
            }
        }
    }

    pub(super) fn swap_panes(&mut self, a: &str, b: &str) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        let mut candidate = self.clone();
        let placeholder = Self::Leaf {
            pane_id: "__corvid_swap__".into(),
        };
        let Some(node_a) = candidate.replace_leaf(a, placeholder) else {
            return false;
        };
        let Some(node_b) = candidate.replace_leaf(b, node_a) else {
            return false;
        };
        if candidate.replace_leaf("__corvid_swap__", node_b).is_none() {
            return false;
        }
        *self = candidate;
        true
    }

    pub(super) fn rearrange_pane(
        &mut self,
        source: &str,
        target: &str,
        edge: corvid_protocol::wire::PaneArrangeEdge,
    ) -> bool {
        use corvid_protocol::wire::PaneArrangeEdge;
        if source == target || !self.contains(source) || !self.contains(target) {
            return false;
        }
        if edge == PaneArrangeEdge::Swap {
            return self.swap_panes(source, target);
        }
        let (axis, before) = match edge {
            PaneArrangeEdge::Left => (SplitAxis::Horizontal, true),
            PaneArrangeEdge::Right => (SplitAxis::Horizontal, false),
            PaneArrangeEdge::Top => (SplitAxis::Vertical, true),
            PaneArrangeEdge::Bottom => (SplitAxis::Vertical, false),
            _ => return false,
        };
        let mut candidate = self.clone();
        if candidate.remove_pane(source) {
            return false;
        }
        let added = Self::Leaf {
            pane_id: source.to_owned(),
        };
        let existing = Self::Leaf {
            pane_id: target.to_owned(),
        };
        let children = if before {
            vec![added, existing]
        } else {
            vec![existing, added]
        };
        if candidate
            .replace_leaf(target, Self::Split { axis, children })
            .is_none()
        {
            return false;
        }
        *self = candidate;
        true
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
    pub(super) auto_name: Option<String>,
    pub(super) auto_name_owner: Option<String>,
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

    #[test]
    fn direct_layout_flips_swaps_and_rearranges_panes() {
        let mut layout = DirectLayout::Split {
            axis: SplitAxis::Horizontal,
            children: vec![
                DirectLayout::Leaf {
                    pane_id: "a".into(),
                },
                DirectLayout::Leaf {
                    pane_id: "b".into(),
                },
            ],
        };
        assert!(layout.flip_parent_axis("a"));
        assert!(matches!(
            layout,
            DirectLayout::Split {
                axis: SplitAxis::Vertical,
                ..
            }
        ));
        assert!(layout.swap_panes("a", "b"));
        assert_eq!(layout.first_pane(), Some("b"));
        assert!(layout.rearrange_pane("a", "b", corvid_protocol::wire::PaneArrangeEdge::Left));
        match layout {
            DirectLayout::Split { axis, children } => {
                assert_eq!(axis, SplitAxis::Horizontal);
                assert_eq!(children[0].first_pane(), Some("a"));
                assert_eq!(children[1].first_pane(), Some("b"));
            }
            _ => panic!("expected horizontal split"),
        }
    }
}
