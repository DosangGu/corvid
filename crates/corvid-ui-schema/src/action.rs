use serde::{Deserialize, Serialize};

/// Semantic host-to-plugin action emitted from a host-rendered declarative UI pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiAction {
    Click {
        action_id: String,
    },
    InputChanged {
        action_id: String,
        value: String,
    },
    Submit {
        action_id: String,
        value: String,
    },
    Toggle {
        action_id: String,
        checked: bool,
    },
    Select {
        action_id: String,
        value: String,
    },
    TabSelect {
        action_id: String,
        tab_id: String,
    },
    TreeSelect {
        action_id: String,
        node_id: String,
    },
    TreeToggle {
        action_id: String,
        node_id: String,
        expanded: bool,
    },
    TreeActivate {
        action_id: String,
        node_id: String,
    },
    ViewportRange {
        action_id: String,
        start: u64,
        end: u64,
    },
    CodeLineClick {
        action_id: String,
        line: u32,
    },
    LinkClick {
        action_id: String,
        href: String,
    },
    MenuAction {
        item_id: String,
        action_id: String,
    },
    KeyShortcut {
        key: String,
        modifiers: u32,
    },
}
