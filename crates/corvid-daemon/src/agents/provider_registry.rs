#[cfg(test)]
use std::path::Path;

#[cfg(test)]
use corvid_core::agent::catalog::MAX_MANIFEST_BYTES;
use corvid_core::agent::{Provider, ProviderCatalog, ProviderId};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchableProvider {
    pub(crate) id: ProviderId,
    pub(crate) label: String,
    pub(crate) program: String,
    pub(crate) known: Option<Provider>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProviderRegistry(ProviderCatalog);

impl ProviderRegistry {
    pub(crate) fn builtin() -> Self {
        Self(ProviderCatalog::builtin())
    }

    pub(crate) fn load_default() -> Self {
        Self(ProviderCatalog::load_default())
    }

    #[cfg(test)]
    pub(crate) fn load_from_dir(dir: &Path) -> Self {
        Self(ProviderCatalog::load_from_dir(dir))
    }

    pub(crate) fn launch_program(&self, id: &ProviderId) -> Option<&str> {
        self.0.launch_program(id)
    }

    pub(crate) fn launchable_providers(&self) -> Vec<LaunchableProvider> {
        let mut list = Vec::new();
        for &known in Provider::LAUNCHABLE {
            let id = ProviderId::from_provider(known);
            if let Some(descriptor) = self.0.all().iter().find(|d| d.id == id && d.launchable)
                && let Some(program) = descriptor.command_names.first()
            {
                list.push(LaunchableProvider {
                    id,
                    label: descriptor.display_name.clone(),
                    program: program.clone(),
                    known: Some(known),
                });
            }
        }
        let mut custom: Vec<_> = self
            .0
            .all()
            .iter()
            .filter(|d| {
                d.launchable && !d.command_names.is_empty() && d.id.into_known_provider().is_none()
            })
            .map(|d| LaunchableProvider {
                id: d.id.clone(),
                label: d.display_name.clone(),
                program: d.command_names[0].clone(),
                known: None,
            })
            .collect();
        custom.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        list.extend(custom);
        list
    }

    pub(crate) fn display_name(&self, id: &ProviderId) -> Option<&str> {
        self.0.display_name(id)
    }

    #[cfg(test)]
    pub(crate) fn contains_id(&self, id: &ProviderId) -> bool {
        self.0.contains_id(id)
    }

    pub(crate) fn resolve_osc_app(&self, app: &str) -> (Provider, Option<ProviderId>) {
        self.0.resolve_osc_app(app)
    }

    #[allow(dead_code)]
    pub(crate) fn wire_descriptors(&self) -> Vec<corvid_protocol::wire::ProviderDescriptor> {
        self.0
            .all()
            .iter()
            .map(|descriptor| corvid_protocol::wire::ProviderDescriptor {
                id: descriptor.id.as_str().to_owned(),
                display_name: descriptor.display_name.clone(),
                osc_app_names: descriptor.osc_app_names.clone(),
                command_names: descriptor.command_names.clone(),
                launchable: descriptor.launchable,
                icon_hint: descriptor.icon_hint.clone(),
                accent_color: descriptor.accent_color.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_builtin_and_unknown_osc_apps() {
        let registry = ProviderRegistry::builtin();
        assert_eq!(
            registry.resolve_osc_app("claude"),
            (Provider::Claude, ProviderId::parse("claude"))
        );
        assert_eq!(
            registry.resolve_osc_app("claude-code"),
            (Provider::Claude, ProviderId::parse("claude"))
        );
        assert_eq!(
            registry.resolve_osc_app("codex"),
            (Provider::Codex, ProviderId::parse("codex"))
        );
        assert_eq!(
            registry.resolve_osc_app("agy"),
            (Provider::Antigravity, ProviderId::parse("antigravity"))
        );
        assert_eq!(
            registry.resolve_osc_app("aider"),
            (Provider::Terminal, ProviderId::parse("aider"))
        );
        assert_eq!(registry.resolve_osc_app("   "), (Provider::Terminal, None));
    }

    #[test]
    fn loads_valid_manifests_and_rejects_invalid_or_duplicate_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("01-aider.json"),
            r#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider"],
                "command_names": ["aider"],
                "launchable": true
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("02-dup-claude.json"),
            r#"{
                "id": "claude",
                "display_name": "Fake Claude",
                "osc_app_names": ["claude"],
                "command_names": ["claude"],
                "launchable": false
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("03-invalid-id.json"),
            r#"{
                "id": "Bad/Id",
                "display_name": "Invalid",
                "osc_app_names": [],
                "command_names": [],
                "launchable": false
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("04-oversized.json"),
            vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize],
        )
        .unwrap();

        let registry = ProviderRegistry::load_from_dir(dir.path());
        assert_eq!(
            registry.resolve_osc_app("aider"),
            (Provider::Terminal, ProviderId::parse("aider"))
        );
        let wire = registry.wire_descriptors();
        assert!(corvid_protocol::valid_provider_descriptors(&wire));
        assert_eq!(wire.iter().filter(|d| d.id == "claude").count(), 1);
        assert_eq!(
            wire.iter().find(|d| d.id == "claude").unwrap().display_name,
            "Claude Code"
        );
        assert!(!wire.iter().any(|d| d.id == "Bad/Id"));
    }

    #[test]
    fn rejects_shell_wrappers_and_matches_osc_app_delimiters() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("01-custom.json"),
            r#"{
                "id": "custom-agent",
                "display_name": "Custom Agent",
                "osc_app_names": ["custom"],
                "command_names": ["custom-cli"],
                "launchable": true
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("02-shell-wrapper.json"),
            r#"{
                "id": "bad-shell",
                "display_name": "Bad Shell",
                "osc_app_names": ["bad-shell"],
                "command_names": ["sh"],
                "launchable": true
            }"#,
        )
        .unwrap();
        // S-11: shell wrappers rejected unconditionally even with empty resume_args, and delimiter-anchored OSC matching.
        std::fs::write(
            dir.path().join("03-empty-resume-shell.json"),
            r#"{
                "id": "bad-pwsh",
                "display_name": "Bad Pwsh",
                "osc_app_names": ["bad-pwsh"],
                "command_names": ["pwsh.exe"],
                "launchable": true
            }"#,
        )
        .unwrap();
        let reloaded = ProviderRegistry::load_from_dir(dir.path());
        assert!(reloaded.contains_id(&ProviderId::parse("custom-agent").unwrap()));
        assert!(!reloaded.contains_id(&ProviderId::parse("bad-shell").unwrap()));
        assert!(!reloaded.contains_id(&ProviderId::parse("bad-pwsh").unwrap()));

        assert_eq!(
            reloaded.resolve_osc_app("claude").1.unwrap().as_str(),
            "claude"
        );
        assert_eq!(
            reloaded.resolve_osc_app("claude-code").1.unwrap().as_str(),
            "claude"
        );
        assert_eq!(
            reloaded.resolve_osc_app("claudette").1.unwrap().as_str(),
            "claudette"
        );
    }
}
