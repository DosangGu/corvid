use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use corvid_core::agent::{Provider, ProviderDescriptor, ProviderId, valid_session_id};
use corvid_protocol::ProtocolFault;

const MAX_MANIFEST_FILES: usize = 32;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024;
const MAX_ALIASES: usize = 16;
const SHELL_WRAPPERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "ash",
    "busybox",
    "env",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchableProvider {
    pub(crate) id: ProviderId,
    pub(crate) label: String,
    pub(crate) program: String,
    pub(crate) known: Option<Provider>,
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderRegistry {
    providers: Vec<ProviderDescriptor>,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ProviderRegistry {
    pub(crate) fn builtin() -> Self {
        Self {
            providers: vec![
                ProviderDescriptor {
                    id: ProviderId::from_provider(Provider::Claude),
                    display_name: "Claude Code".to_owned(),
                    osc_app_names: vec!["claude".to_owned(), "claude-code".to_owned()],
                    command_names: vec!["claude".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    resume_args: vec!["--resume".to_owned(), "{session_id}".to_owned()],
                },
                ProviderDescriptor {
                    id: ProviderId::from_provider(Provider::Codex),
                    display_name: "Codex".to_owned(),
                    osc_app_names: vec!["codex".to_owned()],
                    command_names: vec!["codex".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    resume_args: vec!["resume".to_owned(), "{session_id}".to_owned()],
                },
                ProviderDescriptor {
                    id: ProviderId::from_provider(Provider::Antigravity),
                    display_name: "Antigravity".to_owned(),
                    osc_app_names: vec!["antigravity".to_owned(), "agy".to_owned()],
                    command_names: vec!["agy".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    resume_args: Vec::new(),
                },
            ],
        }
    }

    pub(crate) fn load_default() -> Self {
        let Some(dir) = default_providers_dir() else {
            return Self::builtin();
        };
        Self::load_from_dir(&dir)
    }

    pub(crate) fn load_from_dir(dir: &Path) -> Self {
        let mut registry = Self::builtin();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return registry;
        };
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths.into_iter().take(MAX_MANIFEST_FILES) {
            if let Some(descriptor) = load_manifest(&path)
                && !registry
                    .providers
                    .iter()
                    .any(|existing| existing.id == descriptor.id)
            {
                registry.providers.push(descriptor);
            }
        }
        registry
    }

    pub(crate) fn launch_program(&self, id: &ProviderId) -> Option<&str> {
        self.providers
            .iter()
            .find(|descriptor| &descriptor.id == id && descriptor.launchable)
            .and_then(|descriptor| descriptor.command_names.first().map(String::as_str))
    }

    pub(crate) fn launchable_providers(&self) -> Vec<LaunchableProvider> {
        let mut list = Vec::new();
        for &known in Provider::LAUNCHABLE {
            let id = ProviderId::from_provider(known);
            if let Some(descriptor) = self.providers.iter().find(|d| d.id == id && d.launchable)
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
            .providers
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
        self.providers
            .iter()
            .find(|descriptor| &descriptor.id == id)
            .map(|descriptor| descriptor.display_name.as_str())
    }

    #[allow(dead_code)]
    pub(crate) fn supports_resume(&self, id: &ProviderId) -> bool {
        self.providers.iter().any(|descriptor| {
            &descriptor.id == id
                && !descriptor.command_names.is_empty()
                && !descriptor.resume_args.is_empty()
        })
    }

    pub(crate) fn resume_argv(
        &self,
        id: &ProviderId,
        session_id: &str,
    ) -> Result<(String, Vec<OsString>, String), ProtocolFault> {
        if !valid_session_id(session_id) {
            return Err(ProtocolFault::new(
                "SessionUnverified",
                "invalid saved session identifier",
            ));
        }
        let Some(descriptor) = self
            .providers
            .iter()
            .find(|descriptor| &descriptor.id == id)
            .filter(|descriptor| {
                !descriptor.command_names.is_empty() && !descriptor.resume_args.is_empty()
            })
        else {
            return Err(ProtocolFault::new(
                "ResumeUnsupported",
                "provider does not support native resume; open a shell to continue",
            ));
        };
        let argv = descriptor
            .resume_args
            .iter()
            .map(|arg| OsString::from(arg.replace("{session_id}", session_id)))
            .collect();
        Ok((
            descriptor.command_names[0].clone(),
            argv,
            descriptor.display_name.clone(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn with_extra_descriptors(extra: Vec<ProviderDescriptor>) -> Self {
        let mut registry = Self::builtin();
        for descriptor in extra {
            if valid_descriptor(&descriptor)
                && !registry
                    .providers
                    .iter()
                    .any(|existing| existing.id == descriptor.id)
            {
                registry.providers.push(descriptor);
            }
        }
        registry
    }

    pub(crate) fn contains_id(&self, id: &ProviderId) -> bool {
        self.providers.iter().any(|descriptor| &descriptor.id == id)
    }

    pub(crate) fn resolve_osc_app(&self, app: &str) -> (Provider, Option<ProviderId>) {
        let lower = app.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return (Provider::Terminal, None);
        }
        for descriptor in &self.providers {
            let matches_id = descriptor.id.as_str() == lower;
            let matches_osc = descriptor.osc_app_names.iter().any(|alias| {
                let alias_lower = alias.to_ascii_lowercase();
                alias_lower == lower
                    || lower
                        .strip_prefix(&alias_lower)
                        .is_some_and(|rest| rest.starts_with(['-', '_', '.', '/', ' ', '\t']))
            });
            if matches_id || matches_osc {
                let known = descriptor
                    .id
                    .into_known_provider()
                    .unwrap_or(Provider::Terminal);
                return (known, Some(descriptor.id.clone()));
            }
        }
        (Provider::Terminal, ProviderId::parse(&lower))
    }

    #[allow(dead_code)]
    pub(crate) fn wire_descriptors(&self) -> Vec<corvid_protocol::wire::ProviderDescriptor> {
        self.providers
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

fn default_providers_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(appdata).join("corvid").join("providers"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("corvid").join("providers"));
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("corvid")
            .join("providers"),
    )
}

fn load_manifest(path: &Path) -> Option<ProviderDescriptor> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let descriptor: ProviderDescriptor = serde_json::from_slice(&bytes).ok()?;
    if !valid_descriptor(&descriptor) {
        return None;
    }
    Some(descriptor)
}

fn valid_descriptor(descriptor: &ProviderDescriptor) -> bool {
    ProviderId::is_valid(descriptor.id.as_str())
        && valid_bounded_text(&descriptor.display_name, 64)
        && valid_aliases(&descriptor.osc_app_names)
        && valid_aliases(&descriptor.command_names)
        && valid_resume_args(&descriptor.resume_args)
        && descriptor
            .command_names
            .iter()
            .all(|cmd| is_safe_direct_command(cmd))
        && descriptor
            .icon_hint
            .as_deref()
            .is_none_or(|hint| valid_bounded_text(hint, 64))
        && descriptor
            .accent_color
            .as_deref()
            .is_none_or(|color| valid_bounded_text(color, 32))
}

fn valid_resume_args(args: &[String]) -> bool {
    args.len() <= MAX_ALIASES
        && args.iter().all(|arg| valid_bounded_text(arg, 64))
        && (args.is_empty() || args.iter().any(|arg| arg.contains("{session_id}")))
}

fn is_safe_direct_command(cmd: &str) -> bool {
    !cmd.contains('/')
        && !cmd.contains('\\')
        && !SHELL_WRAPPERS.contains(&cmd.to_ascii_lowercase().as_str())
}

fn valid_bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn valid_aliases(aliases: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    aliases.len() <= MAX_ALIASES
        && aliases
            .iter()
            .all(|alias| valid_bounded_text(alias, 64) && seen.insert(alias.as_str()))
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
