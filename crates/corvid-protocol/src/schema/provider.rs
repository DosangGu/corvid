pub fn valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_provider_ids() {
        assert!(valid_provider_id("claude"));
        assert!(valid_provider_id("aider-cli_2"));
        assert!(!valid_provider_id(""));
        assert!(!valid_provider_id("Aider"));
        assert!(!valid_provider_id("bad/id"));
        assert!(!valid_provider_id(&"a".repeat(65)));
    }
}
