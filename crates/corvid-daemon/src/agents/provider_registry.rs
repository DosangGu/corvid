use std::ffi::OsString;
#[cfg(test)]
use std::path::Path;

#[cfg(test)]
use corvid_core::agent::ProviderDescriptor;
#[cfg(test)]
use corvid_core::agent::catalog::MAX_MANIFEST_BYTES;
use corvid_core::agent::{Provider, ProviderCatalog, ProviderId, ResumeSpecError};
use corvid_protocol::ProtocolFault;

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

    #[allow(dead_code)]
    pub(crate) fn supports_resume(&self, id: &ProviderId) -> bool {
        self.0.supports_resume(id)
    }

    pub(crate) fn resume_argv(
        &self,
        id: &ProviderId,
        session_id: &str,
    ) -> Result<(String, Vec<OsString>, String), ProtocolFault> {
        match self.0.resolve_resume_spec(id, session_id) {
            Ok(spec) => Ok((
                spec.program,
                spec.argv.into_iter().map(OsString::from).collect(),
                spec.display_name,
            )),
            Err(ResumeSpecError::InvalidSessionId) => Err(ProtocolFault::new(
                "SessionUnverified",
                "invalid saved session identifier",
            )),
            Err(ResumeSpecError::UnsupportedProvider) => Err(ProtocolFault::new(
                "ResumeUnsupported",
                "provider does not support native resume; open a shell to continue",
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_extra_descriptors(extra: Vec<ProviderDescriptor>) -> Self {
        Self(ProviderCatalog::with_extra_descriptors(extra))
    }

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
    fn resolves_resume_argv_and_rejects_unsafe_specs() {
        let registry = ProviderRegistry::builtin();
        assert!(registry.supports_resume(&ProviderId::parse("claude").unwrap()));
        assert!(registry.supports_resume(&ProviderId::parse("codex").unwrap()));
        assert!(!registry.supports_resume(&ProviderId::parse("antigravity").unwrap()));

        let (prog, argv, label) = registry
            .resume_argv(&ProviderId::parse("claude").unwrap(), "ses_123")
            .unwrap();
        assert_eq!(prog, "claude");
        assert_eq!(label, "Claude Code");
        assert_eq!(
            argv,
            vec![OsString::from("--resume"), OsString::from("ses_123")]
        );

        let (prog, argv, _) = registry
            .resume_argv(&ProviderId::parse("codex").unwrap(), "ses_456")
            .unwrap();
        assert_eq!(prog, "codex");
        assert_eq!(
            argv,
            vec![OsString::from("resume"), OsString::from("ses_456")]
        );

        let err = registry
            .resume_argv(&ProviderId::parse("antigravity").unwrap(), "agy_1")
            .unwrap_err();
        assert_eq!(err.code, "ResumeUnsupported");

        let err = registry
            .resume_argv(&ProviderId::parse("claude").unwrap(), "--flag-injection")
            .unwrap_err();
        assert_eq!(err.code, "SessionUnverified");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("01-custom.json"),
            r#"{
                "id": "custom-agent",
                "display_name": "Custom Agent",
                "osc_app_names": ["custom"],
                "command_names": ["custom-cli"],
                "launchable": true,
                "resume_args": ["chat", "--id", "{session_id}"]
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
                "launchable": true,
                "resume_args": ["-c", "{session_id}"]
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("03-missing-placeholder.json"),
            r#"{
                "id": "bad-args",
                "display_name": "Bad Args",
                "osc_app_names": ["bad-args"],
                "command_names": ["custom-cli"],
                "launchable": true,
                "resume_args": ["--resume"]
            }"#,
        )
        .unwrap();

        let custom = ProviderRegistry::load_from_dir(dir.path());
        let (prog, argv, _) = custom
            .resume_argv(&ProviderId::parse("custom-agent").unwrap(), "abc")
            .unwrap();
        assert_eq!(prog, "custom-cli");
        assert_eq!(
            argv,
            vec![
                OsString::from("chat"),
                OsString::from("--id"),
                OsString::from("abc"),
            ]
        );
        assert!(!custom.supports_resume(&ProviderId::parse("bad-shell").unwrap()));
        assert!(!custom.supports_resume(&ProviderId::parse("bad-args").unwrap()));

        // S-11: shell wrappers rejected unconditionally even with empty resume_args, and delimiter-anchored OSC matching.
        std::fs::write(
            dir.path().join("04-empty-resume-shell.json"),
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
