use thiserror::Error;

use crate::action::UiAction;
use crate::node::{ImageSource, TreeNode, UiNode, UiNodeKind, UiTree};

pub const MAX_UI_TREE_JSON_BYTES: usize = 200 * 1024;
pub const MAX_UI_ACTION_JSON_BYTES: usize = 32 * 1024;
pub const MAX_UI_NODES: usize = 4_096;
pub const MAX_UI_DEPTH: usize = 32;
pub const MAX_TEXT_BYTES: usize = 32 * 1024;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_IMAGE_BYTES: usize = 128 * 1024;
pub const MAX_CODE_LINES_PER_SLICE: usize = 512;
pub const MAX_HIGHLIGHTS_PER_VIEW: usize = 4_096;
pub const MIN_SPLIT_RATIO_PERMILLE: u16 = 50;
pub const MAX_SPLIT_RATIO_PERMILLE: u16 = 950;

#[derive(Debug, Error)]
pub enum UiSchemaError {
    #[error("invalid JSON payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("UI tree JSON exceeds maximum size ({0} > {MAX_UI_TREE_JSON_BYTES} bytes)")]
    TreeTooLarge(usize),
    #[error("UI action JSON exceeds maximum size ({0} > {MAX_UI_ACTION_JSON_BYTES} bytes)")]
    ActionTooLarge(usize),
    #[error("UI tree exceeds maximum node count ({0} > {MAX_UI_NODES})")]
    MaxNodesExceeded(usize),
    #[error("UI tree exceeds maximum nesting depth ({0} > {MAX_UI_DEPTH})")]
    MaxDepthExceeded(usize),
    #[error("invalid identifier: {0}")]
    InvalidId(String),
    #[error("invalid display text: {0}")]
    InvalidText(String),
    #[error(
        "invalid split ratio permille ({0}); expected {MIN_SPLIT_RATIO_PERMILLE}..={MAX_SPLIT_RATIO_PERMILLE}"
    )]
    InvalidSplitRatio(u16),
    #[error("image payload exceeds maximum size ({0} > {MAX_IMAGE_BYTES} bytes)")]
    ImageTooLarge(usize),
    #[error("code view slice exceeds maximum line count ({0} > {MAX_CODE_LINES_PER_SLICE})")]
    TooManyCodeLines(usize),
    #[error("code view highlights exceed maximum count ({0} > {MAX_HIGHLIGHTS_PER_VIEW})")]
    TooManyHighlights(usize),
    #[error("invalid viewport range ({start}..{end})")]
    InvalidViewportRange { start: u64, end: u64 },
}

impl UiTree {
    pub fn new(root: UiNode) -> Self {
        Self {
            root,
            focus_node_id: None,
            status_summary: None,
        }
    }

    pub fn validate(&self) -> Result<(), UiSchemaError> {
        if let Some(id) = self.focus_node_id.as_deref() {
            validate_id(id)?;
        }
        if let Some(summary) = self.status_summary.as_deref() {
            validate_single_line(summary)?;
        }
        let mut nodes = 0usize;
        validate_node(&self.root, 1, &mut nodes)
    }

    pub fn to_validated_json(&self) -> Result<Vec<u8>, UiSchemaError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_UI_TREE_JSON_BYTES {
            return Err(UiSchemaError::TreeTooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    pub fn from_validated_json(bytes: &[u8]) -> Result<Self, UiSchemaError> {
        if bytes.len() > MAX_UI_TREE_JSON_BYTES {
            return Err(UiSchemaError::TreeTooLarge(bytes.len()));
        }
        let tree: Self = serde_json::from_slice(bytes)?;
        tree.validate()?;
        Ok(tree)
    }
}

impl UiAction {
    pub fn validate(&self) -> Result<(), UiSchemaError> {
        match self {
            Self::Click { action_id } => validate_id(action_id),
            Self::InputChanged { action_id, value } | Self::Submit { action_id, value } => {
                validate_id(action_id)?;
                validate_multiline(value)
            }
            Self::Toggle { action_id, .. } => validate_id(action_id),
            Self::Select { action_id, value } => {
                validate_id(action_id)?;
                validate_single_line(value)
            }
            Self::TabSelect { action_id, tab_id } => {
                validate_id(action_id)?;
                validate_id(tab_id)
            }
            Self::TreeSelect { action_id, node_id }
            | Self::TreeToggle {
                action_id, node_id, ..
            }
            | Self::TreeActivate { action_id, node_id } => {
                validate_id(action_id)?;
                validate_id(node_id)
            }
            Self::ViewportRange {
                action_id,
                start,
                end,
            } => {
                validate_id(action_id)?;
                if end < start {
                    return Err(UiSchemaError::InvalidViewportRange {
                        start: *start,
                        end: *end,
                    });
                }
                Ok(())
            }
            Self::CodeLineClick { action_id, .. } => validate_id(action_id),
            Self::LinkClick { action_id, href } => {
                validate_id(action_id)?;
                validate_single_line(href)
            }
            Self::MenuAction { item_id, action_id } => {
                validate_id(item_id)?;
                validate_id(action_id)
            }
            Self::KeyShortcut { key, .. } => validate_id(key),
        }
    }

    pub fn to_validated_json(&self) -> Result<Vec<u8>, UiSchemaError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_UI_ACTION_JSON_BYTES {
            return Err(UiSchemaError::ActionTooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    pub fn from_validated_json(bytes: &[u8]) -> Result<Self, UiSchemaError> {
        if bytes.len() > MAX_UI_ACTION_JSON_BYTES {
            return Err(UiSchemaError::ActionTooLarge(bytes.len()));
        }
        let action: Self = serde_json::from_slice(bytes)?;
        action.validate()?;
        Ok(action)
    }
}

fn validate_node(node: &UiNode, depth: usize, count: &mut usize) -> Result<(), UiSchemaError> {
    if depth > MAX_UI_DEPTH {
        return Err(UiSchemaError::MaxDepthExceeded(depth));
    }
    *count += 1;
    if *count > MAX_UI_NODES {
        return Err(UiSchemaError::MaxNodesExceeded(*count));
    }
    if let Some(id) = node.id.as_deref() {
        validate_id(id)?;
    }

    match &node.kind {
        UiNodeKind::Text { value, .. } => validate_multiline(value)?,
        UiNodeKind::Badge { label, .. } => validate_single_line(label)?,
        UiNodeKind::Button {
            action_id, label, ..
        } => {
            validate_id(action_id)?;
            validate_single_line(label)?;
        }
        UiNodeKind::IconButton {
            action_id,
            icon,
            tooltip,
            ..
        } => {
            validate_id(action_id)?;
            validate_id(icon)?;
            validate_single_line(tooltip)?;
        }
        UiNodeKind::Toggle {
            action_id, label, ..
        } => {
            validate_id(action_id)?;
            validate_single_line(label)?;
        }
        UiNodeKind::Select {
            action_id,
            value,
            options,
            ..
        } => {
            validate_id(action_id)?;
            validate_single_line(value)?;
            for opt in options {
                validate_single_line(&opt.value)?;
                validate_single_line(&opt.label)?;
            }
        }
        UiNodeKind::TextInput {
            action_id,
            value,
            placeholder,
            ..
        } => {
            validate_id(action_id)?;
            validate_multiline(value)?;
            validate_single_line(placeholder)?;
        }
        UiNodeKind::HeaderBar {
            title,
            subtitle,
            actions,
        } => {
            validate_single_line(title)?;
            if let Some(sub) = subtitle.as_deref() {
                validate_single_line(sub)?;
            }
            for child in actions {
                validate_node(child, depth + 1, count)?;
            }
        }
        UiNodeKind::StatusBar { items } | UiNodeKind::Toolbar { items } => {
            for child in items {
                validate_node(child, depth + 1, count)?;
            }
        }
        UiNodeKind::Banner {
            message, action, ..
        } => {
            validate_single_line(message)?;
            if let Some(act) = action {
                validate_node(act, depth + 1, count)?;
            }
        }
        UiNodeKind::Tabs {
            action_id,
            active_id,
            tabs,
        } => {
            validate_id(action_id)?;
            if !active_id.is_empty() {
                validate_id(active_id)?;
            }
            for tab in tabs {
                validate_id(&tab.id)?;
                validate_single_line(&tab.label)?;
                if let Some(badge) = tab.badge.as_deref() {
                    validate_single_line(badge)?;
                }
            }
        }
        UiNodeKind::Divider | UiNodeKind::Spacer => {}
        UiNodeKind::EmptyState {
            title,
            description,
            action,
        } => {
            validate_single_line(title)?;
            if let Some(desc) = description.as_deref() {
                validate_multiline(desc)?;
            }
            if let Some(act) = action {
                validate_node(act, depth + 1, count)?;
            }
        }
        UiNodeKind::Card {
            item_id,
            title,
            subtitle,
            body,
            menu_actions,
            ..
        } => {
            validate_id(item_id)?;
            validate_single_line(title)?;
            if let Some(sub) = subtitle.as_deref() {
                validate_single_line(sub)?;
            }
            for child in body {
                validate_node(child, depth + 1, count)?;
            }
            for menu in menu_actions {
                validate_id(&menu.id)?;
                validate_single_line(&menu.label)?;
            }
        }
        UiNodeKind::VirtualList {
            viewport_action_id,
            items,
            ..
        } => {
            validate_id(viewport_action_id)?;
            for child in items {
                validate_node(child, depth + 1, count)?;
            }
        }
        UiNodeKind::Tree {
            action_id,
            nodes,
            viewport_action_id,
        } => {
            validate_id(action_id)?;
            if let Some(vp) = viewport_action_id.as_deref() {
                validate_id(vp)?;
            }
            for tree_node in nodes {
                validate_tree_node(tree_node, depth + 1, count)?;
            }
        }
        UiNodeKind::CodeView {
            language,
            lines,
            highlights,
            annotations,
            line_click_action_id,
            ..
        } => {
            if let Some(lang) = language.as_deref() {
                validate_id(lang)?;
            }
            if let Some(act) = line_click_action_id.as_deref() {
                validate_id(act)?;
            }
            if lines.len() > MAX_CODE_LINES_PER_SLICE {
                return Err(UiSchemaError::TooManyCodeLines(lines.len()));
            }
            let total_highlights =
                highlights.len() + lines.iter().map(|line| line.spans.len()).sum::<usize>();
            if total_highlights > MAX_HIGHLIGHTS_PER_VIEW {
                return Err(UiSchemaError::TooManyHighlights(total_highlights));
            }
            for line in lines {
                validate_multiline(&line.text)?;
            }
            for ann in annotations {
                validate_single_line(&ann.text)?;
            }
        }
        UiNodeKind::DiffView { hunks } => {
            let mut total_lines = 0usize;
            for hunk in hunks {
                validate_single_line(&hunk.header)?;
                total_lines += hunk.lines.len();
                if total_lines > MAX_CODE_LINES_PER_SLICE {
                    return Err(UiSchemaError::TooManyCodeLines(total_lines));
                }
                for line in &hunk.lines {
                    validate_multiline(&line.text)?;
                }
            }
        }
        UiNodeKind::Markdown {
            content,
            link_action_id,
        } => {
            validate_multiline(content)?;
            if let Some(act) = link_action_id.as_deref() {
                validate_id(act)?;
            }
        }
        UiNodeKind::Image { source, alt, .. } => {
            validate_single_line(alt)?;
            match source {
                ImageSource::AssetIcon(name) => validate_id(name)?,
                ImageSource::PngBytes(bytes) => {
                    if bytes.len() > MAX_IMAGE_BYTES {
                        return Err(UiSchemaError::ImageTooLarge(bytes.len()));
                    }
                }
            }
        }
        UiNodeKind::Row { children, .. } | UiNodeKind::Column { children, .. } => {
            for child in children {
                validate_node(child, depth + 1, count)?;
            }
        }
        UiNodeKind::Split {
            ratio_permille,
            first,
            second,
            ..
        } => {
            if !(MIN_SPLIT_RATIO_PERMILLE..=MAX_SPLIT_RATIO_PERMILLE).contains(ratio_permille) {
                return Err(UiSchemaError::InvalidSplitRatio(*ratio_permille));
            }
            validate_node(first, depth + 1, count)?;
            validate_node(second, depth + 1, count)?;
        }
        UiNodeKind::Scroll { child } | UiNodeKind::Box { child, .. } => {
            validate_node(child, depth + 1, count)?;
        }
    }
    Ok(())
}

fn validate_tree_node(
    node: &TreeNode,
    depth: usize,
    count: &mut usize,
) -> Result<(), UiSchemaError> {
    if depth > MAX_UI_DEPTH {
        return Err(UiSchemaError::MaxDepthExceeded(depth));
    }
    *count += 1;
    if *count > MAX_UI_NODES {
        return Err(UiSchemaError::MaxNodesExceeded(*count));
    }
    validate_id(&node.id)?;
    validate_single_line(&node.label)?;
    if let Some(icon) = node.icon.as_deref() {
        validate_id(icon)?;
    }
    if let Some(badge) = node.badge.as_deref() {
        validate_single_line(badge)?;
    }
    for child in &node.children {
        validate_tree_node(child, depth + 1, count)?;
    }
    Ok(())
}

fn validate_id(value: &str) -> Result<(), UiSchemaError> {
    if value.is_empty() || value.len() > MAX_ID_BYTES || value.chars().any(char::is_control) {
        return Err(UiSchemaError::InvalidId(value.to_owned()));
    }
    Ok(())
}

fn validate_single_line(value: &str) -> Result<(), UiSchemaError> {
    if value.len() > MAX_TEXT_BYTES || value.chars().any(char::is_control) {
        return Err(UiSchemaError::InvalidText(value.chars().take(64).collect()));
    }
    Ok(())
}

fn validate_multiline(value: &str) -> Result<(), UiSchemaError> {
    if value.len() > MAX_TEXT_BYTES
        || value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err(UiSchemaError::InvalidText(value.chars().take(64).collect()));
    }
    Ok(())
}
