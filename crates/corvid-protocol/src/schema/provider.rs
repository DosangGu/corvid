use std::collections::BTreeSet;

use crate::framing::session::valid_id;
use crate::wire::{ProviderAdapter, ProviderDescriptor, ProviderProfile};

const MAX_PROFILES: usize = 16;
const MAX_PROVIDER_DESCRIPTORS: usize = 64;
const MAX_PROVIDER_ALIASES: usize = 16;

pub fn valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn valid_provider_descriptors(descriptors: &[ProviderDescriptor]) -> bool {
    let mut ids = BTreeSet::new();
    descriptors.len() <= MAX_PROVIDER_DESCRIPTORS
        && descriptors.iter().all(|descriptor| {
            valid_provider_id(&descriptor.id)
                && ids.insert(descriptor.id.as_str())
                && valid_bounded_text(&descriptor.display_name, 64)
                && valid_alias_list(&descriptor.osc_app_names)
                && valid_alias_list(&descriptor.command_names)
                && descriptor
                    .icon_hint
                    .as_deref()
                    .is_none_or(|hint| valid_bounded_text(hint, 64))
                && descriptor
                    .accent_color
                    .as_deref()
                    .is_none_or(|color| valid_bounded_text(color, 32))
        })
}

fn valid_bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn valid_alias_list(aliases: &[String]) -> bool {
    aliases.len() <= MAX_PROVIDER_ALIASES
        && aliases.iter().all(|alias| valid_bounded_text(alias, 64))
}

pub(crate) fn valid_profiles(profiles: &[ProviderProfile]) -> bool {
    let mut identities = BTreeSet::new();
    profiles.len() <= MAX_PROFILES
        && profiles.iter().all(|profile| {
            profile.provider > 0
                && valid_id(&profile.version)
                && identities.insert((profile.provider, profile.version.as_str()))
                && profile.adapter.as_ref().is_some_and(valid_adapter)
        })
}

pub(crate) fn valid_adapter(adapter: &ProviderAdapter) -> bool {
    let mut kinds = BTreeSet::new();
    adapter.mode > 0
        && adapter.schema_revision > 0
        && distinct_positive(&adapter.qualified_events, 32)
        && distinct_positive(&adapter.correlation, 16)
        && adapter.capabilities.len() <= 32
        && adapter.capabilities.iter().all(|capability| {
            capability.kind > 0
                && kinds.insert(capability.kind)
                && capability.qualification > 0
                && capability.reason.len() <= 1024
                && !capability.reason.chars().any(char::is_control)
        })
}

fn distinct_positive(values: &[i32], limit: usize) -> bool {
    let mut seen = BTreeSet::new();
    values.len() <= limit && values.iter().all(|value| *value > 0 && seen.insert(*value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_descriptor(id: &str) -> ProviderDescriptor {
        ProviderDescriptor {
            id: id.to_owned(),
            display_name: "Aider".to_owned(),
            osc_app_names: vec!["aider".to_owned()],
            command_names: vec!["aider".to_owned()],
            launchable: true,
            icon_hint: Some("terminal".to_owned()),
            accent_color: Some("#38bdf8".to_owned()),
        }
    }

    #[test]
    fn validates_provider_ids_and_descriptors() {
        assert!(valid_provider_id("claude"));
        assert!(valid_provider_id("aider-cli_2"));
        assert!(!valid_provider_id(""));
        assert!(!valid_provider_id("Aider"));
        assert!(!valid_provider_id("bad/id"));
        assert!(!valid_provider_id(&"a".repeat(65)));

        assert!(valid_provider_descriptors(&[sample_descriptor("aider")]));
        assert!(!valid_provider_descriptors(&[
            sample_descriptor("aider"),
            sample_descriptor("aider")
        ]));

        let mut invalid_name = sample_descriptor("aider");
        invalid_name.display_name.clear();
        assert!(!valid_provider_descriptors(&[invalid_name]));

        let mut invalid_alias = sample_descriptor("aider");
        invalid_alias.osc_app_names.push("bad\napp".to_owned());
        assert!(!valid_provider_descriptors(&[invalid_alias]));
    }
}
