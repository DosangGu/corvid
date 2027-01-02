//! Corvid Design System tokens and declarative plugin UI schema.
//!
//! This crate has zero OS, GPUI, or async runtime dependencies so it compiles
//! identically for native hosts (`corvid-desktop`, `corvid-extension-host`) and
//! `wasm32-unknown-unknown` plugin guests.

mod action;
mod builder;
mod node;
mod tokens;
mod validate;

pub use action::UiAction;
pub use node::{
    CodeAnnotation, CodeLine, CodeLineHighlight, CodeSpan, DiffHunk, DiffLine, DiffLineKind,
    ImageSource, MenuAction, SelectOption, TabItem, TreeNode, UiNode, UiNodeKind, UiTree,
};
pub use tokens::{
    AlignToken, BorderToken, ButtonVariant, JustifyToken, RadiusToken, SpaceToken, SurfaceToken,
    SyntaxTokenKind, TextStyleToken, ToneToken,
};
pub use validate::{
    MAX_CODE_LINES_PER_SLICE, MAX_HIGHLIGHTS_PER_VIEW, MAX_ID_BYTES, MAX_IMAGE_BYTES,
    MAX_SPLIT_RATIO_PERMILLE, MAX_TEXT_BYTES, MAX_UI_ACTION_JSON_BYTES, MAX_UI_DEPTH, MAX_UI_NODES,
    MAX_UI_TREE_JSON_BYTES, MIN_SPLIT_RATIO_PERMILLE, UiSchemaError,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_complex_declarative_tree() {
        let tree = UiTree {
            root: UiNode::column(
                vec![
                    UiNode::header_bar(
                        "Code Reader",
                        Some("src/main.rs".into()),
                        vec![UiNode::button("open", "Open", ButtonVariant::Secondary)],
                    ),
                    UiNode::split(
                        280,
                        true,
                        UiNode::tree(
                            "files",
                            vec![TreeNode {
                                id: "src".into(),
                                label: "src".into(),
                                icon: Some("folder".into()),
                                badge: None,
                                expanded: true,
                                selected: false,
                                children: vec![TreeNode {
                                    id: "src/main.rs".into(),
                                    label: "main.rs".into(),
                                    icon: Some("file-code".into()),
                                    badge: Some("M".into()),
                                    expanded: false,
                                    selected: true,
                                    children: Vec::new(),
                                }],
                            }],
                            Some("file-tree".into()),
                        ),
                        UiNode::code_view(
                            Some("rust".into()),
                            1,
                            vec![CodeLine {
                                number: 1,
                                text: "fn main() { println!(\"hi\"); }".into(),
                                spans: vec![CodeSpan {
                                    start: 0,
                                    end: 2,
                                    kind: SyntaxTokenKind::Keyword,
                                }],
                            }],
                            vec![CodeLineHighlight {
                                line: 1,
                                tone: ToneToken::Accent,
                            }],
                            vec![CodeAnnotation {
                                line: 1,
                                text: "Entry point".into(),
                                tone: ToneToken::Muted,
                            }],
                            Some("code-click".into()),
                        ),
                    ),
                    UiNode::card(
                        "agent-1",
                        "Claude Code",
                        Some("working".into()),
                        ToneToken::Accent,
                        vec![UiNode::badge("running", ToneToken::Success)],
                        vec![MenuAction {
                            id: "focus".into(),
                            label: "Focus Pane".into(),
                            tone: ToneToken::Default,
                        }],
                    ),
                    UiNode::status_bar(vec![UiNode::text(
                        "Ln 1",
                        TextStyleToken::Caption,
                        ToneToken::Muted,
                    )]),
                ],
                SpaceToken::Sm,
                SpaceToken::Xs,
                AlignToken::Stretch,
            ),
            focus_node_id: Some("files".into()),
            status_summary: Some("Reading src/main.rs".into()),
        };

        let bytes = tree.to_validated_json().expect("valid tree json");
        let decoded = UiTree::from_validated_json(&bytes).expect("round-trip valid");
        assert_eq!(decoded, tree);
    }

    #[test]
    fn rejects_invalid_tree_constraints() {
        // Depth exceeded
        let mut node = UiNode::text("leaf", TextStyleToken::Body, ToneToken::Default);
        for _ in 0..=MAX_UI_DEPTH {
            node = UiNode::scroll("s", node);
        }
        let deep_tree = UiTree::new(node);
        assert!(matches!(
            deep_tree.validate(),
            Err(UiSchemaError::MaxDepthExceeded(_))
        ));

        // Invalid split ratio
        let bad_split = UiTree::new(UiNode::split(10, true, UiNode::spacer(), UiNode::spacer()));
        assert!(matches!(
            bad_split.validate(),
            Err(UiSchemaError::InvalidSplitRatio(_))
        ));

        // Control char in id
        let bad_id = UiTree::new(
            UiNode::text("ok", TextStyleToken::Body, ToneToken::Default).with_id("bad\nid"),
        );
        assert!(matches!(
            bad_id.validate(),
            Err(UiSchemaError::InvalidId(_))
        ));

        // Oversize image
        let big_image = UiTree::new(UiNode {
            id: None,
            kind: UiNodeKind::Image {
                source: ImageSource::PngBytes(vec![0u8; MAX_IMAGE_BYTES + 1]),
                alt: "huge".into(),
                width_px: None,
                height_px: None,
            },
        });
        assert!(matches!(
            big_image.validate(),
            Err(UiSchemaError::ImageTooLarge(_))
        ));
    }

    #[test]
    fn round_trips_and_validates_actions() {
        let action = UiAction::ViewportRange {
            action_id: "code-scroll".into(),
            start: 100,
            end: 180,
        };
        let bytes = action.to_validated_json().expect("valid action");
        let decoded = UiAction::from_validated_json(&bytes).expect("round-trip action");
        assert_eq!(decoded, action);

        let empty_action = UiAction::Click {
            action_id: String::new(),
        };
        assert!(matches!(
            empty_action.validate(),
            Err(UiSchemaError::InvalidId(_))
        ));
    }
}
