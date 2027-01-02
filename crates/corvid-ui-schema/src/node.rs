use serde::{Deserialize, Serialize};

use crate::tokens::{
    AlignToken, BorderToken, ButtonVariant, JustifyToken, RadiusToken, SpaceToken, SurfaceToken,
    SyntaxTokenKind, TextStyleToken, ToneToken,
};

/// Top-level keyed declarative UI tree emitted by a plugin pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiTree {
    pub root: UiNode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_summary: Option<String>,
}

/// A single node inside a [`UiTree`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub kind: UiNodeKind,
}

/// Layer 1 semantic components and Layer 2 token-based layout primitives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiNodeKind {
    // --- Layer 1: Semantic components ---
    Text {
        value: String,
        #[serde(default)]
        style: TextStyleToken,
        #[serde(default)]
        tone: ToneToken,
        #[serde(default)]
        wrap: bool,
    },
    Badge {
        label: String,
        #[serde(default)]
        tone: ToneToken,
    },
    Button {
        action_id: String,
        label: String,
        #[serde(default)]
        variant: ButtonVariant,
        #[serde(default)]
        disabled: bool,
    },
    IconButton {
        action_id: String,
        icon: String,
        tooltip: String,
        #[serde(default)]
        variant: ButtonVariant,
        #[serde(default)]
        disabled: bool,
    },
    Toggle {
        action_id: String,
        label: String,
        checked: bool,
        #[serde(default)]
        disabled: bool,
    },
    Select {
        action_id: String,
        value: String,
        options: Vec<SelectOption>,
        #[serde(default)]
        disabled: bool,
    },
    TextInput {
        action_id: String,
        value: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        disabled: bool,
    },
    HeaderBar {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        #[serde(default)]
        actions: Vec<UiNode>,
    },
    StatusBar {
        items: Vec<UiNode>,
    },
    Banner {
        message: String,
        #[serde(default)]
        tone: ToneToken,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<Box<UiNode>>,
    },
    Tabs {
        action_id: String,
        active_id: String,
        tabs: Vec<TabItem>,
    },
    Toolbar {
        items: Vec<UiNode>,
    },
    Divider,
    EmptyState {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<Box<UiNode>>,
    },
    Card {
        item_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        #[serde(default)]
        tone: ToneToken,
        #[serde(default)]
        body: Vec<UiNode>,
        #[serde(default)]
        menu_actions: Vec<MenuAction>,
    },
    VirtualList {
        viewport_action_id: String,
        total_items: u64,
        window_start: u64,
        items: Vec<UiNode>,
    },
    Tree {
        action_id: String,
        nodes: Vec<TreeNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewport_action_id: Option<String>,
    },
    CodeView {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        start_line: u32,
        lines: Vec<CodeLine>,
        #[serde(default)]
        highlights: Vec<CodeLineHighlight>,
        #[serde(default)]
        annotations: Vec<CodeAnnotation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line_click_action_id: Option<String>,
    },
    DiffView {
        hunks: Vec<DiffHunk>,
    },
    Markdown {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_action_id: Option<String>,
    },
    Image {
        source: ImageSource,
        alt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_px: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_px: Option<u32>,
    },

    // --- Layer 2: Token-based layout primitives ---
    Row {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: SpaceToken,
        #[serde(default)]
        padding: SpaceToken,
        #[serde(default)]
        align: AlignToken,
        #[serde(default)]
        justify: JustifyToken,
        #[serde(default)]
        wrap: bool,
    },
    Column {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: SpaceToken,
        #[serde(default)]
        padding: SpaceToken,
        #[serde(default)]
        align: AlignToken,
    },
    Split {
        ratio_permille: u16,
        horizontal: bool,
        first: Box<UiNode>,
        second: Box<UiNode>,
    },
    Scroll {
        child: Box<UiNode>,
    },
    Spacer,
    Box {
        child: Box<UiNode>,
        #[serde(default)]
        surface: SurfaceToken,
        #[serde(default)]
        border: BorderToken,
        #[serde(default)]
        padding: SpaceToken,
        #[serde(default)]
        radius: RadiusToken,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabItem {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub tone: ToneToken,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default)]
    pub expanded: bool,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub children: Vec<TreeNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeLine {
    pub number: u32,
    pub text: String,
    #[serde(default)]
    pub spans: Vec<CodeSpan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSpan {
    pub start: u32,
    pub end: u32,
    pub kind: SyntaxTokenKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeLineHighlight {
    pub line: u32,
    #[serde(default)]
    pub tone: ToneToken,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeAnnotation {
    pub line: u32,
    pub text: String,
    #[serde(default)]
    pub tone: ToneToken,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    #[default]
    Context,
    Addition,
    Deletion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ImageSource {
    AssetIcon(String),
    PngBytes(Vec<u8>),
}
