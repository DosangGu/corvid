use anyhow::{Context, Result};
use semver::Version;

pub mod connection;
pub mod desktop;
#[cfg(windows)]
pub mod launch;
#[cfg(windows)]
pub mod lifecycle;
pub mod scope;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix_lifecycle;

pub const NAME: &str = "Corvid Agent Deck";

/// Parse `corvid-agent-deck --version` stdout, accepting both the canonical
/// binary name and the `corvid-agent-deck-ui` package name emitted by 0.15.0.
pub fn parse_version_response(output: &str) -> Result<Version> {
    let text = output.trim();
    let version = text
        .strip_prefix("corvid-agent-deck ")
        .or_else(|| text.strip_prefix("corvid-agent-deck-ui "))
        .context("unexpected Agent Deck version response")?;
    Ok(Version::parse(version)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_and_legacy_package_prefixes() {
        assert_eq!(
            parse_version_response("corvid-agent-deck 0.15.0\n").unwrap(),
            Version::new(0, 15, 0)
        );
        assert_eq!(
            parse_version_response("corvid-agent-deck-ui 0.15.0\r\n").unwrap(),
            Version::new(0, 15, 0)
        );
    }

    #[test]
    fn rejects_unexpected_prefix_or_invalid_semver() {
        let error = parse_version_response("other-bin 0.15.0").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected Agent Deck version response")
        );
        assert!(parse_version_response("corvid-agent-deck not-a-version").is_err());
    }
}
