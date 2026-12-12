use base64::{Engine, engine::general_purpose::STANDARD};

use crate::wire::UserVar;

pub const MAX_USER_VARS: usize = 16;
pub const MAX_USER_VAR_KEY_BYTES: usize = 64;
pub const MAX_USER_VAR_VALUE_BYTES: usize = 256;

/// Parses the `<key>=<base64>` payload of an `OSC 1337;SetUserVar=<key>=<base64>` sequence.
///
/// Returns `Some((key, Some(value)))` to set/update a variable, `Some((key, None))` when the
/// decoded value is empty (signalling deletion), or `None` if the key/encoding/value is invalid.
pub fn parse_set_user_var(payload: &str) -> Option<(String, Option<String>)> {
    let (key, encoded) = payload.split_once('=')?;
    if !is_valid_key(key) {
        return None;
    }
    if encoded.is_empty() {
        return Some((key.to_owned(), None));
    }
    let decoded = STANDARD.decode(encoded.as_bytes()).ok()?;
    if decoded.is_empty() {
        return Some((key.to_owned(), None));
    }
    if decoded.len() > MAX_USER_VAR_VALUE_BYTES {
        return None;
    }
    let value = String::from_utf8(decoded).ok()?;
    if value.chars().any(char::is_control) {
        return None;
    }
    Some((key.to_owned(), Some(value)))
}

fn is_valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_USER_VAR_KEY_BYTES
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// Formats curated `OSC 1337;SetUserVar` keys (`git_branch`, `venv`, `k8s_ctx`, `kubecontext`)
/// into a compact header summary.
pub fn format_user_vars(vars: &[UserVar]) -> Option<String> {
    if vars.is_empty() {
        return None;
    }
    let find = |key: &str| {
        vars.iter()
            .find(|var| var.key == key && !var.value.is_empty())
            .map(|var| var.value.as_str())
    };
    let mut parts = Vec::new();
    if let Some(branch) = find("git_branch") {
        parts.push(format!("git:{branch}"));
    }
    if let Some(venv) = find("venv") {
        parts.push(format!("venv:{venv}"));
    }
    if let Some(k8s) = find("k8s_ctx").or_else(|| find("kubecontext")) {
        parts.push(format!("k8s:{k8s}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_base64_and_deletes_on_empty() {
        assert_eq!(
            parse_set_user_var("git_branch=bWFpbg=="),
            Some(("git_branch".to_owned(), Some("main".to_owned())))
        );
        assert_eq!(
            parse_set_user_var("git_branch="),
            Some(("git_branch".to_owned(), None))
        );
    }

    #[test]
    fn rejects_invalid_keys_control_chars_and_oversized_values() {
        assert_eq!(parse_set_user_var("bad key=bWFpbg=="), None);
        assert_eq!(parse_set_user_var("=bWFpbg=="), None);
        assert_eq!(
            parse_set_user_var(&format!("{}=bWFpbg==", "a".repeat(65))),
            None
        );
        assert_eq!(parse_set_user_var("git_branch=not_base64!"), None);
        // "a\nb" -> "YQpi"
        assert_eq!(parse_set_user_var("git_branch=YQpi"), None);
        let oversized = STANDARD.encode(vec![b'x'; MAX_USER_VAR_VALUE_BYTES + 1]);
        assert_eq!(parse_set_user_var(&format!("k={oversized}")), None);
    }

    #[test]
    fn formats_curated_user_vars_in_priority_order() {
        let vars = vec![
            UserVar {
                key: "custom_secret".to_owned(),
                value: "ignored".to_owned(),
            },
            UserVar {
                key: "kubecontext".to_owned(),
                value: "staging".to_owned(),
            },
            UserVar {
                key: "git_branch".to_owned(),
                value: "feat/osc".to_owned(),
            },
            UserVar {
                key: "venv".to_owned(),
                value: ".venv".to_owned(),
            },
        ];
        assert_eq!(
            format_user_vars(&vars).as_deref(),
            Some("git:feat/osc · venv:.venv · k8s:staging")
        );
    }
}
