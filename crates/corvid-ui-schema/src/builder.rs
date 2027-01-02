use crate::node::{
    CodeAnnotation, CodeLine, CodeLineHighlight, DiffHunk, MenuAction, SelectOption, TabItem,
    TreeNode, UiNode, UiNodeKind,
};
use crate::tokens::{
    AlignToken, BorderToken, ButtonVariant, JustifyToken, RadiusToken, SpaceToken, SurfaceToken,
    TextStyleToken, ToneToken,
};

impl UiNode {
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn text(value: impl Into<String>, style: TextStyleToken, tone: ToneToken) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Text {
                value: value.into(),
                style,
                tone,
                wrap: false,
            },
        }
    }

    pub fn badge(label: impl Into<String>, tone: ToneToken) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Badge {
                label: label.into(),
                tone,
            },
        }
    }

    pub fn button(
        action_id: impl Into<String>,
        label: impl Into<String>,
        variant: ButtonVariant,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Button {
                action_id: action_id.into(),
                label: label.into(),
                variant,
                disabled: false,
            },
        }
    }

    pub fn icon_button(
        action_id: impl Into<String>,
        icon: impl Into<String>,
        tooltip: impl Into<String>,
        variant: ButtonVariant,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::IconButton {
                action_id: action_id.into(),
                icon: icon.into(),
                tooltip: tooltip.into(),
                variant,
                disabled: false,
            },
        }
    }

    pub fn toggle(action_id: impl Into<String>, label: impl Into<String>, checked: bool) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Toggle {
                action_id: action_id.into(),
                label: label.into(),
                checked,
                disabled: false,
            },
        }
    }

    pub fn select(
        action_id: impl Into<String>,
        value: impl Into<String>,
        options: Vec<SelectOption>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Select {
                action_id: action_id.into(),
                value: value.into(),
                options,
                disabled: false,
            },
        }
    }

    pub fn text_input(
        action_id: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::TextInput {
                action_id: action_id.into(),
                value: value.into(),
                placeholder: placeholder.into(),
                disabled: false,
            },
        }
    }

    pub fn header_bar(
        title: impl Into<String>,
        subtitle: Option<String>,
        actions: Vec<UiNode>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::HeaderBar {
                title: title.into(),
                subtitle,
                actions,
            },
        }
    }

    pub fn status_bar(items: Vec<UiNode>) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::StatusBar { items },
        }
    }

    pub fn banner(message: impl Into<String>, tone: ToneToken, action: Option<UiNode>) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Banner {
                message: message.into(),
                tone,
                action: action.map(Box::new),
            },
        }
    }

    pub fn tabs(
        action_id: impl Into<String>,
        active_id: impl Into<String>,
        tabs: Vec<TabItem>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Tabs {
                action_id: action_id.into(),
                active_id: active_id.into(),
                tabs,
            },
        }
    }

    pub fn toolbar(items: Vec<UiNode>) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Toolbar { items },
        }
    }

    pub fn divider() -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Divider,
        }
    }

    pub fn empty_state(
        title: impl Into<String>,
        description: Option<String>,
        action: Option<UiNode>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::EmptyState {
                title: title.into(),
                description,
                action: action.map(Box::new),
            },
        }
    }

    pub fn card(
        item_id: impl Into<String>,
        title: impl Into<String>,
        subtitle: Option<String>,
        tone: ToneToken,
        body: Vec<UiNode>,
        menu_actions: Vec<MenuAction>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Card {
                item_id: item_id.into(),
                title: title.into(),
                subtitle,
                tone,
                body,
                menu_actions,
            },
        }
    }

    pub fn virtual_list(
        id: impl Into<String>,
        viewport_action_id: impl Into<String>,
        total_items: u64,
        window_start: u64,
        items: Vec<UiNode>,
    ) -> Self {
        Self {
            id: Some(id.into()),
            kind: UiNodeKind::VirtualList {
                viewport_action_id: viewport_action_id.into(),
                total_items,
                window_start,
                items,
            },
        }
    }

    pub fn tree(
        action_id: impl Into<String>,
        nodes: Vec<TreeNode>,
        viewport_action_id: Option<String>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Tree {
                action_id: action_id.into(),
                nodes,
                viewport_action_id,
            },
        }
    }

    pub fn code_view(
        language: Option<String>,
        start_line: u32,
        lines: Vec<CodeLine>,
        highlights: Vec<CodeLineHighlight>,
        annotations: Vec<CodeAnnotation>,
        line_click_action_id: Option<String>,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::CodeView {
                language,
                start_line,
                lines,
                highlights,
                annotations,
                line_click_action_id,
            },
        }
    }

    pub fn diff_view(hunks: Vec<DiffHunk>) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::DiffView { hunks },
        }
    }

    pub fn markdown(content: impl Into<String>, link_action_id: Option<String>) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Markdown {
                content: content.into(),
                link_action_id,
            },
        }
    }

    pub fn row(
        children: Vec<UiNode>,
        gap: SpaceToken,
        padding: SpaceToken,
        align: AlignToken,
        justify: JustifyToken,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Row {
                children,
                gap,
                padding,
                align,
                justify,
                wrap: false,
            },
        }
    }

    pub fn column(
        children: Vec<UiNode>,
        gap: SpaceToken,
        padding: SpaceToken,
        align: AlignToken,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Column {
                children,
                gap,
                padding,
                align,
            },
        }
    }

    pub fn split(ratio_permille: u16, horizontal: bool, first: UiNode, second: UiNode) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Split {
                ratio_permille,
                horizontal,
                first: Box::new(first),
                second: Box::new(second),
            },
        }
    }

    pub fn scroll(id: impl Into<String>, child: UiNode) -> Self {
        Self {
            id: Some(id.into()),
            kind: UiNodeKind::Scroll {
                child: Box::new(child),
            },
        }
    }

    pub fn spacer() -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Spacer,
        }
    }

    pub fn container(
        child: UiNode,
        surface: SurfaceToken,
        border: BorderToken,
        padding: SpaceToken,
        radius: RadiusToken,
    ) -> Self {
        Self {
            id: None,
            kind: UiNodeKind::Box {
                child: Box::new(child),
                surface,
                border,
                padding,
                radius,
            },
        }
    }
}
