use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use corvid_core::agent::{ProviderId, valid_session_id};
use corvid_plugin_sdk::LauncherItem;
use serde::{Deserialize, Serialize};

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
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedResumeSpec {
    pub provider_id: ProviderId,
    pub display_name: String,
    pub program: String,
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCatalogEntry {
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
}

#[derive(Clone, Debug, Default)]
pub struct ProviderCatalog {
    providers: Vec<ProviderCatalogEntry>,
}

impl ProviderCatalog {
    pub fn builtin() -> Self {
        Self {
            providers: vec![
                ProviderCatalogEntry {
                    id: ProviderId::parse("claude").expect("valid builtin provider id"),
                    display_name: "Claude Code".to_owned(),
                    osc_app_names: vec!["claude".to_owned(), "claude-code".to_owned()],
                    command_names: vec!["claude".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: vec!["--resume".to_owned(), "{session_id}".to_owned()],
                },
                ProviderCatalogEntry {
                    id: ProviderId::parse("codex").expect("valid builtin provider id"),
                    display_name: "Codex".to_owned(),
                    osc_app_names: vec!["codex".to_owned()],
                    command_names: vec!["codex".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: vec!["resume".to_owned(), "{session_id}".to_owned()],
                },
                ProviderCatalogEntry {
                    id: ProviderId::parse("antigravity").expect("valid builtin provider id"),
                    display_name: "Antigravity".to_owned(),
                    osc_app_names: vec!["antigravity".to_owned(), "agy".to_owned()],
                    command_names: vec!["agy".to_owned()],
                    launchable: true,
                    icon_hint: None,
                    accent_color: None,
                    launch_args: Vec::new(),
                    resume_args: Vec::new(),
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

    pub fn launcher_items(&self) -> Vec<LauncherItem> {
        self.launchable()
            .into_iter()
            .map(|entry| LauncherItem {
                id: entry.id.as_str().to_owned(),
                label: entry.display_name.clone(),
                detail: entry.command_names.first().cloned(),
                provider_id: entry.id.as_str().to_owned(),
            })
            .collect()
    }

    pub fn resumable(&self) -> Vec<&ProviderCatalogEntry> {
        self.providers
            .iter()
            .filter(|entry| !entry.command_names.is_empty() && !entry.resume_args.is_empty())
            .collect()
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

fn load_manifest(path: &Path) -> Option<ProviderCatalogEntry> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let descriptor: ProviderCatalogEntry = serde_json::from_slice(&bytes).ok()?;
    if !valid_descriptor(&descriptor) {
        return None;
    }
    Some(descriptor)
}

fn valid_descriptor(descriptor: &ProviderCatalogEntry) -> bool {
    ProviderId::is_valid(descriptor.id.as_str())
        && valid_bounded_text(&descriptor.display_name, 64)
        && valid_aliases(&descriptor.osc_app_names)
        && valid_aliases(&descriptor.command_names)
        && valid_aliases(&descriptor.launch_args)
        && valid_resume_args(&descriptor.resume_args)
        && (descriptor.resume_args.is_empty()
            || descriptor
                .command_names
                .iter()
                .all(|cmd| is_safe_direct_command(cmd)))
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
