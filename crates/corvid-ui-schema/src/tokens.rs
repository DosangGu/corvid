use serde::{Deserialize, Serialize};

/// Background surface token mapped to the active Desktop theme palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceToken {
    #[default]
    Transparent,
    Background,
    Panel,
    Surface,
    SurfaceHover,
    SurfaceActive,
}

/// Border color token mapped to the active Desktop theme palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BorderToken {
    #[default]
    None,
    Default,
    Active,
    Accent,
    Warning,
    Danger,
}

/// Foreground / semantic status tone token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToneToken {
    #[default]
    Default,
    Muted,
    Accent,
    Attention,
    Warning,
    Success,
    Danger,
}

/// Spacing token for gaps and padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceToken {
    #[default]
    None,
    Xs,
    Sm,
    Md,
    Lg,
}

/// Corner radius token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RadiusToken {
    #[default]
    None,
    Sm,
    Md,
}

/// Typography style token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextStyleToken {
    Caption,
    #[default]
    Body,
    BodyStrong,
    Title,
    Mono,
}

/// Cross-axis alignment token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlignToken {
    #[default]
    Start,
    Center,
    End,
    Stretch,
}

/// Main-axis justification token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JustifyToken {
    #[default]
    Start,
    Center,
    End,
    Between,
}

/// Button visual emphasis variant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonVariant {
    Primary,
    #[default]
    Secondary,
    Ghost,
    Danger,
}

/// Semantic syntax highlight token kind for hybrid `CodeView` rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntaxTokenKind {
    #[default]
    Plain,
    Keyword,
    Type,
    Function,
    String,
    Number,
    Comment,
    Operator,
    Punctuation,
    Constant,
    Variable,
    Property,
    Attribute,
    Macro,
    Addition,
    Deletion,
    Highlight,
    SearchMatch,
}
