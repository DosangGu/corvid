use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use corvid_plugin_sdk::PluginCommand;
use serde::{Deserialize, Serialize};

pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.starts_with('-') && !id.chars().any(char::is_control)
}

/// Extensible provider identifier (`[a-z0-9_-]`, 1..=64 ASCII bytes).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderId(String);

impl ProviderId {
    pub const TERMINAL: &'static str = "terminal";

    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        Self::is_valid(&normalized).then_some(Self(normalized))
    }

    pub fn is_valid(raw: &str) -> bool {
        !raw.is_empty()
            && raw.len() <= 64
            && raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

const MAX_MANIFEST_FILES: usize = 32;
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: ProviderId,
    pub display_name: String,
    #[serde(default)]
    pub osc_app_names: Vec<String>,
    #[serde(default)]
    pub command_names: Vec<String>,
    #[serde(default)]
    pub launchable: bool,
    #[serde(default)]
    pub icon_hint: Option<String>,
    #[serde(default)]
    pub accent_color: Option<String>,
    #[serde(default)]
    pub launch_args: Vec<String>,
    #[serde(default)]
    pub resume_args: Vec<String>,
    #[serde(default)]
    pub prompt_args: Vec<String>,
    #[serde(default)]
    pub mcp_args: Vec<String>,
}

pub type ProviderCatalogEntry = ProviderDescriptor;

pub const LAUNCH_COMMAND_PREFIX: &str = "launch-";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedGuidedLaunchSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub argv: Vec<String>,
    pub prompt_passed_via_argv: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedResumeSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub program: String,
    pub argv: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ProviderCatalog {
    providers: Vec<ProviderDescriptor>,
}

impl Default for ProviderCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ProviderCatalog {
    pub fn builtin() -> Self {
        Self {
            providers: vec![
                ProviderDescriptor {
                    id: ProviderId::parse("claude").expect("valid claude provider id"),
                    display_name: "Claude Code".to_owned(),
                    osc_app_names: vec!["claude".to_owned(), "claude-code".to_owned()],
                    command_names: vec!["claude".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: vec!["--resume".to_owned(), "{session_id}".to_owned()],
                    prompt_args: vec!["{prompt}".to_owned()],
                    mcp_args: Vec::new(),
                },
                ProviderDescriptor {
                    id: ProviderId::parse("codex").expect("valid codex provider id"),
                    display_name: "Codex".to_owned(),
                    osc_app_names: vec!["codex".to_owned()],
                    command_names: vec!["codex".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: vec!["resume".to_owned(), "{session_id}".to_owned()],
                    prompt_args: vec!["{prompt}".to_owned()],
                    mcp_args: Vec::new(),
                },
                ProviderDescriptor {
                    id: ProviderId::parse("antigravity").expect("valid antigravity provider id"),
                    display_name: "Antigravity".to_owned(),
                    osc_app_names: vec!["antigravity".to_owned(), "agy".to_owned()],
                    command_names: vec!["agy".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: vec!["--resume".to_owned(), "{session_id}".to_owned()],
                    prompt_args: Vec::new(),
                    mcp_args: Vec::new(),
                },
            ],
        }
    }

    pub fn load_default() -> Self {
        let Some(dir) = default_providers_dir() else {
            return Self::builtin();
        };
        Self::load_from_dir(&dir)
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let mut catalog = Self::builtin();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return catalog;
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
                && !catalog
                    .providers
                    .iter()
                    .any(|existing| existing.id == descriptor.id)
            {
                catalog.providers.push(descriptor);
            }
        }
        catalog
    }

    pub fn all(&self) -> &[ProviderCatalogEntry] {
        &self.providers
    }

    pub fn launchable(&self) -> Vec<&ProviderCatalogEntry> {
        self.providers
            .iter()
            .filter(|entry| entry.launchable && !entry.command_names.is_empty())
            .collect()
    }

    pub fn launch_commands(&self) -> Vec<PluginCommand> {
        self.launchable()
            .into_iter()
            .map(|entry| PluginCommand {
                id: format!("{LAUNCH_COMMAND_PREFIX}{}", entry.id.as_str()),
                title: format!("Launch {}", entry.display_name),
                action_id: None,
            })
            .collect()
    }

    pub fn resolve_launch_spec(&self, id: &ProviderId) -> Option<ResolvedLaunchSpec> {
        let entry = self
            .providers
            .iter()
            .find(|entry| &entry.id == id && entry.launchable)?;
        let program = entry.command_names.first()?.clone();
        let mut argv = Vec::with_capacity(1 + entry.launch_args.len());
        argv.push(program);
        argv.extend(entry.launch_args.iter().cloned());
        Some(ResolvedLaunchSpec {
            provider_id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            argv,
        })
    }

    pub fn resolve_guided_launch_spec(
        &self,
        id: &ProviderId,
        prompt: Option<&str>,
        mcp_config_path: Option<&str>,
    ) -> Option<ResolvedGuidedLaunchSpec> {
        let entry = self
            .providers
            .iter()
            .find(|entry| &entry.id == id && entry.launchable)?;
        let program = entry.command_names.first()?.clone();
        let mut argv = Vec::with_capacity(
            1 + entry.launch_args.len() + entry.mcp_args.len() + entry.prompt_args.len(),
        );
        argv.push(program);
        argv.extend(entry.launch_args.iter().cloned());
        if let Some(cfg_path) = mcp_config_path.filter(|s| !s.is_empty())
            && !entry.mcp_args.is_empty()
        {
            for arg in &entry.mcp_args {
                argv.push(arg.replace("{mcp_config}", cfg_path));
            }
        }
        let mut prompt_passed_via_argv = false;
        if let Some(prompt_text) = prompt.filter(|s| !s.is_empty())
            && !entry.prompt_args.is_empty()
        {
            for arg in &entry.prompt_args {
                argv.push(arg.replace("{prompt}", prompt_text));
            }
            prompt_passed_via_argv = true;
        }
        Some(ResolvedGuidedLaunchSpec {
            provider_id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            argv,
            prompt_passed_via_argv,
        })
    }

    pub fn resumable(&self) -> Vec<&ProviderCatalogEntry> {
        self.providers
            .iter()
            .filter(|entry| !entry.command_names.is_empty() && !entry.resume_args.is_empty())
            .collect()
    }

    pub fn contains_id(&self, id: &ProviderId) -> bool {
        self.providers.iter().any(|descriptor| &descriptor.id == id)
    }

    pub fn supports_resume(&self, id: &ProviderId) -> bool {
        self.providers.iter().any(|descriptor| {
            &descriptor.id == id
                && !descriptor.command_names.is_empty()
                && !descriptor.resume_args.is_empty()
        })
    }

    pub fn launch_program(&self, id: &ProviderId) -> Option<&str> {
        self.providers
            .iter()
            .find(|descriptor| &descriptor.id == id && descriptor.launchable)
            .and_then(|descriptor| descriptor.command_names.first().map(String::as_str))
    }

    pub fn resolve_osc_app(&self, app: &str) -> Option<ProviderId> {
        let lower = app.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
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
                return Some(descriptor.id.clone());
            }
        }
        ProviderId::parse(&lower)
    }

    pub fn resolve_resume_spec(
        &self,
        provider_id: &ProviderId,
        session_id: &str,
    ) -> Result<ResolvedResumeSpec, (&'static str, String)> {
        if !valid_session_id(session_id) {
            return Err((
                "InvalidArgument",
                "invalid saved session identifier".to_owned(),
            ));
        }
        let Some(entry) = self
            .providers
            .iter()
            .find(|entry| &entry.id == provider_id)
            .filter(|entry| !entry.command_names.is_empty() && !entry.resume_args.is_empty())
        else {
            return Err((
                "ResumeUnsupported",
                format!(
                    "provider '{}' does not support native resume",
                    provider_id.as_str()
                ),
            ));
        };
        let argv = entry
            .resume_args
            .iter()
            .map(|arg| arg.replace("{session_id}", session_id))
            .collect();
        Ok(ResolvedResumeSpec {
            provider_id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            program: entry.command_names[0].clone(),
            argv,
        })
    }
}

pub fn default_providers_dir() -> Option<PathBuf> {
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

pub fn valid_descriptor(descriptor: &ProviderDescriptor) -> bool {
    ProviderId::is_valid(descriptor.id.as_str())
        && valid_bounded_text(&descriptor.display_name, 64)
        && valid_aliases(&descriptor.osc_app_names)
        && valid_aliases(&descriptor.command_names)
        && valid_launch_args(&descriptor.launch_args)
        && valid_resume_args(&descriptor.resume_args)
        && valid_prompt_args(&descriptor.prompt_args)
        && valid_mcp_args(&descriptor.mcp_args)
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

fn valid_launch_args(args: &[String]) -> bool {
    args.len() <= MAX_ALIASES && args.iter().all(|arg| valid_bounded_text(arg, 64))
}

fn valid_resume_args(args: &[String]) -> bool {
    args.len() <= MAX_ALIASES
        && args.iter().all(|arg| valid_bounded_text(arg, 64))
        && (args.is_empty() || args.iter().any(|arg| arg.contains("{session_id}")))
}

fn valid_prompt_args(args: &[String]) -> bool {
    args.len() <= MAX_ALIASES
        && args.iter().all(|arg| {
            valid_bounded_text(arg, 64)
                && !matches!(arg.as_str(), "-p" | "--print" | "--prompt-noninteractive")
        })
        && (args.is_empty() || args.iter().any(|arg| arg.contains("{prompt}")))
}

fn valid_mcp_args(args: &[String]) -> bool {
    args.len() <= MAX_ALIASES
        && args.iter().all(|arg| valid_bounded_text(arg, 64))
        && (args.is_empty() || args.iter().any(|arg| arg.contains("{mcp_config}")))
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
    fn rejects_shell_wrappers_even_without_resume_args() {
        for wrapper in ["sh", "bash", "csh", "pwsh.exe", "env"] {
            let desc = ProviderDescriptor {
                id: ProviderId::parse("bad-wrapper").unwrap(),
                display_name: "Bad".to_owned(),
                osc_app_names: Vec::new(),
                command_names: vec![wrapper.to_owned()],
                launchable: true,
                icon_hint: None,
                accent_color: None,
                launch_args: Vec::new(),
                resume_args: Vec::new(),
                prompt_args: Vec::new(),
                mcp_args: Vec::new(),
            };
            assert!(!valid_descriptor(&desc), "{wrapper} must be rejected");
        }
    }

    #[test]
    fn guided_launch_templates_reject_headless_flags_and_support_clipboard_fallback() {
        let catalog = ProviderCatalog::builtin();
        let claude = catalog
            .resolve_guided_launch_spec(
                &ProviderId::parse("claude").unwrap(),
                Some("Explain main.rs"),
                None,
            )
            .unwrap();
        assert!(claude.prompt_passed_via_argv);
        assert_eq!(claude.argv, vec!["claude", "Explain main.rs"]);

        let codex = catalog
            .resolve_guided_launch_spec(
                &ProviderId::parse("codex").unwrap(),
                Some("Trace flow"),
                None,
            )
            .unwrap();
        assert!(codex.prompt_passed_via_argv);
        assert_eq!(codex.argv, vec!["codex", "Trace flow"]);

        let agy = catalog
            .resolve_guided_launch_spec(
                &ProviderId::parse("antigravity").unwrap(),
                Some("Explain"),
                None,
            )
            .unwrap();
        assert!(!agy.prompt_passed_via_argv);
        assert_eq!(agy.argv, vec!["agy"]);

        for flag in ["-p", "--print"] {
            let bad = ProviderDescriptor {
                id: ProviderId::parse("bad-headless").unwrap(),
                display_name: "Bad".to_owned(),
                osc_app_names: Vec::new(),
                command_names: vec!["agent".to_owned()],
                launchable: true,
                icon_hint: None,
                accent_color: None,
                launch_args: Vec::new(),
                resume_args: Vec::new(),
                prompt_args: vec![flag.to_owned(), "{prompt}".to_owned()],
                mcp_args: Vec::new(),
            };
            assert!(!valid_descriptor(&bad), "{flag} must be rejected");
        }
    }

    #[test]
    fn resolves_osc_prefix_only_at_delimiter_boundaries() {
        let catalog = ProviderCatalog::builtin();
        assert_eq!(
            catalog.resolve_osc_app("claude-code-2"),
            ProviderId::parse("claude")
        );
        assert_eq!(
            catalog.resolve_osc_app("codex_foo"),
            ProviderId::parse("codex")
        );
        assert_eq!(
            catalog.resolve_osc_app("claudeus"),
            ProviderId::parse("claudeus")
        );
        assert_eq!(catalog.resolve_osc_app("   "), None);
    }

    #[test]
    fn custom_provider_loading_skips_unsafe_wrappers_and_allows_valid_manifests() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("01-custom.json"),
            br#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider", "aider-chat"],
                "command_names": ["aider"],
                "launchable": true
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("02-bad-shell.json"),
            br#"{
                "id": "bad-shell",
                "display_name": "Bad Shell",
                "command_names": ["bash"],
                "launchable": true
            }"#,
        )
        .unwrap();

        let catalog = ProviderCatalog::load_from_dir(dir.path());
        assert!(catalog.contains_id(&ProviderId::parse("aider").unwrap()));
        assert!(!catalog.contains_id(&ProviderId::parse("bad-shell").unwrap()));
        assert_eq!(
            catalog.resolve_osc_app("aider-chat-2"),
            ProviderId::parse("aider")
        );
    }
}
