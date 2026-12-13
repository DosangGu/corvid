//! Generic terminal-program attention state and normalized app identifiers.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Normalizes and validates an application identifier (`[a-z0-9_-]`, 1..=64 ASCII bytes).
pub fn normalize_app_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    (!normalized.is_empty()
        && normalized.len() <= 64
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'))
    .then_some(normalized)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionCause {
    Input,
    Response,
    Failure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    pub id: Uuid,
    pub cause: AttentionCause,
    pub created_unix_ms: u64,
    pub acknowledged_unix_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_app_id_validation() {
        assert_eq!(
            normalize_app_id("  Aider-CLI_2 ").as_deref(),
            Some("aider-cli_2")
        );
        assert!(normalize_app_id("aider-cli_2").is_some());
        assert!(normalize_app_id("").is_none());
        assert!(normalize_app_id("a\nb").is_none());
        assert!(normalize_app_id("a.b").is_none());
        assert!(normalize_app_id("bad/id").is_none());
        assert!(normalize_app_id(&"a".repeat(64)).is_some());
        assert!(normalize_app_id(&"x".repeat(65)).is_none());
    }
}
