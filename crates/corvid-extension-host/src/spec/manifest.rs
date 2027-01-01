use std::collections::BTreeSet;
use std::path::{Component, Path};

use anyhow::{Context, Result, ensure};
use corvid_protocol::{
    MAX_HTTP_DOMAINS_PER_PLUGIN, MAX_SERVICES_PER_PLUGIN, valid_command_id, valid_command_title,
    valid_config_subdir, valid_http_domain, valid_item_id, valid_plugin_id,
    valid_plugin_pane_title, valid_service_id, valid_view_kind,
};
use serde::{Deserialize, Serialize};

use crate::permissions::PluginPermission;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: u64 = 32 * 1024;
pub const MAX_PLUGINS: usize = 32;
pub const MAX_READ_CONFIG_SUBDIRS: usize = 8;
pub const MAX_PANES_PER_PLUGIN_MANIFEST: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTrust {
    Bundled,
    #[default]
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginKind {
    UiSurface,
    Pane,
    BackgroundService,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginScope {
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginRuntime {
    #[default]
    Native,
    Wasm,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEntrypoint {
    #[serde(default)]
    pub unix: Option<String>,
    #[serde(default)]
    pub windows: Option<String>,
    #[serde(default)]
    pub macos_app: Option<String>,
    #[serde(default)]
    pub wasm: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsContribution {
    pub category: String,
    pub description: String,
    pub open_action: String,
    #[serde(default)]
    pub open_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandContribution {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneContribution {
    pub view_kind: String,
    pub title: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub handles_file_links: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionPaneTarget {
    pub plugin_id: String,
    pub view_kind: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContributions {
    #[serde(default)]
    pub settings: Option<SettingsContribution>,
    #[serde(default)]
    pub commands: Vec<CommandContribution>,
    #[serde(default)]
    pub panes: Vec<PaneContribution>,
    #[serde(default)]
    pub companion_panes: Vec<CompanionPaneTarget>,
    #[serde(default)]
    pub mcp_services: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxProfile {
    #[default]
    Strict,
    OffscreenPane,
    UiSurface,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxConfig {
    #[serde(default)]
    pub profile: Option<SandboxProfile>,
    #[serde(default)]
    pub allow_http_domains: Vec<String>,
    #[serde(default)]
    pub read_config_subdirs: Vec<String>,
    #[serde(default)]
    pub read_home_subdirs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub publisher: String,
    #[serde(default)]
    pub trust: PluginTrust,
    pub kind: Vec<PluginKind>,
    #[serde(default)]
    pub scope: BTreeSet<PluginScope>,
    #[serde(default)]
    pub runtime: PluginRuntime,
    pub min_corvid_version: String,
    pub entrypoint: PluginEntrypoint,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub provides: BTreeSet<String>,
    #[serde(default)]
    pub requires: BTreeSet<String>,
    #[serde(default)]
    pub permissions: BTreeSet<PluginPermission>,
    #[serde(default)]
    pub contributions: PluginContributions,
}

impl PluginManifest {
    pub fn supports_scope(&self, scope: PluginScope) -> bool {
        self.scope.is_empty() || self.scope.contains(&scope)
    }

    pub fn effective_sandbox_profile(&self) -> SandboxProfile {
        if self.runtime == PluginRuntime::Wasm {
            return SandboxProfile::Strict;
        }
        if let Some(profile) = self.sandbox.profile {
            return profile;
        }
        if self.kind.contains(&PluginKind::UiSurface) {
            SandboxProfile::UiSurface
        } else if self.kind.contains(&PluginKind::Pane) {
            SandboxProfile::OffscreenPane
        } else {
            SandboxProfile::Strict
        }
    }

    /// Populates structural permissions that are directly implied by `kind`,
    /// `provides`, `requires`, and `contributions` so manifests do not have to
    /// repeat them manually.
    pub fn normalize_implied_permissions(&mut self) {
        if !self.provides.is_empty() {
            self.permissions.insert(PluginPermission::ServiceProvide);
        }
        if !self.requires.is_empty() {
            self.permissions.insert(PluginPermission::ServiceConsume);
        }
        if self.contributions.settings.is_some() {
            self.permissions.insert(PluginPermission::UiSettings);
        }
        if !self.contributions.commands.is_empty() {
            self.permissions.insert(PluginPermission::UiCommands);
        }
        if self.kind.contains(&PluginKind::UiSurface) {
            self.permissions.insert(PluginPermission::UiSurface);
        }
        if self.kind.contains(&PluginKind::Pane)
            || !self.contributions.panes.is_empty()
            || !self.contributions.companion_panes.is_empty()
        {
            self.permissions.insert(PluginPermission::UiPane);
        }
    }

    pub fn load_from_file(path: &Path, expected_trust: PluginTrust) -> Result<Self> {
        use std::io::Read as _;

        let link_meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("failed to stat manifest {}", path.display()))?;
        ensure!(
            !link_meta.file_type().is_symlink() && link_meta.file_type().is_file(),
            "plugin manifest must be a regular non-symlink file"
        );
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open manifest {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("failed to stat opened manifest {}", path.display()))?;
        ensure!(meta.is_file(), "plugin manifest must be a regular file");
        ensure!(
            meta.len() <= MAX_MANIFEST_BYTES,
            "plugin manifest exceeds {} bytes",
            MAX_MANIFEST_BYTES
        );
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_MANIFEST_BYTES as usize));
        file.take(MAX_MANIFEST_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed to read manifest {}", path.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_MANIFEST_BYTES,
            "plugin manifest exceeds {} bytes",
            MAX_MANIFEST_BYTES
        );
        let mut manifest: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid plugin manifest JSON in {}", path.display()))?;
        // Never allow a user-installed manifest to elevate itself to Bundled trust.
        manifest.trust = expected_trust;
        manifest.normalize_implied_permissions();
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            "unsupported plugin manifest schema_version {}",
            self.schema_version
        );
        ensure!(valid_plugin_id(&self.id), "invalid plugin id '{}'", self.id);
        ensure!(valid_bounded_text(&self.name, 64), "invalid plugin name");
        ensure!(
            valid_bounded_text(&self.publisher, 64),
            "invalid plugin publisher"
        );
        semver::Version::parse(&self.version)
            .with_context(|| format!("invalid plugin version '{}'", self.version))?;
        let min_ver = semver::Version::parse(&self.min_corvid_version)
            .with_context(|| format!("invalid min_corvid_version '{}'", self.min_corvid_version))?;
        let current_ver = semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("CARGO_PKG_VERSION must be valid SemVer");
        let min_core = (min_ver.major, min_ver.minor, min_ver.patch);
        let cur_core = (current_ver.major, current_ver.minor, current_ver.patch);
        ensure!(
            min_core <= cur_core,
            "plugin '{}' requires Corvid >= {} (current: {})",
            self.id,
            self.min_corvid_version,
            env!("CARGO_PKG_VERSION")
        );
        ensure!(!self.kind.is_empty(), "plugin kind must not be empty");
        if self.runtime == PluginRuntime::Wasm {
            ensure!(
                !self.kind.contains(&PluginKind::UiSurface),
                "wasm plugin cannot declare ui-surface kind"
            );
        }

        self.validate_entrypoint()?;
        self.validate_sandbox()?;
        self.validate_services()?;
        self.validate_contributions()?;
        Ok(())
    }

    fn validate_sandbox(&self) -> Result<()> {
        if self.sandbox.profile == Some(SandboxProfile::UiSurface) {
            ensure!(
                self.runtime != PluginRuntime::Wasm,
                "wasm plugin cannot use ui-surface sandbox profile"
            );
            ensure!(
                self.kind.contains(&PluginKind::UiSurface),
                "ui-surface sandbox profile requires ui-surface plugin kind"
            );
        }
        if self.sandbox.profile == Some(SandboxProfile::OffscreenPane) {
            ensure!(
                self.runtime != PluginRuntime::Wasm,
                "wasm plugin cannot use offscreen-pane sandbox profile"
            );
            ensure!(
                self.kind.contains(&PluginKind::Pane),
                "offscreen-pane sandbox profile requires pane plugin kind"
            );
        }
        ensure!(
            self.sandbox.allow_http_domains.len() <= MAX_HTTP_DOMAINS_PER_PLUGIN,
            "too many allow_http_domains entries (max {MAX_HTTP_DOMAINS_PER_PLUGIN})"
        );
        for domain in &self.sandbox.allow_http_domains {
            ensure!(
                valid_http_domain(domain),
                "invalid sandbox allow_http_domains entry '{domain}'"
            );
        }
        ensure!(
            self.sandbox.read_config_subdirs.len() <= MAX_READ_CONFIG_SUBDIRS,
            "too many read_config_subdirs entries (max {MAX_READ_CONFIG_SUBDIRS})"
        );
        let mut seen_subdirs = BTreeSet::new();
        for subdir in &self.sandbox.read_config_subdirs {
            ensure!(
                valid_config_subdir(subdir),
                "invalid sandbox read_config_subdirs entry '{subdir}'"
            );
            ensure!(
                seen_subdirs.insert(subdir.as_str()),
                "duplicate sandbox read_config_subdirs entry '{subdir}'"
            );
        }
        ensure!(
            self.sandbox.read_home_subdirs.len() <= 8,
            "too many read_home_subdirs entries (max 8)"
        );
        let mut seen_home_subdirs = BTreeSet::new();
        for subdir in &self.sandbox.read_home_subdirs {
            ensure!(
                valid_home_subdir(subdir),
                "invalid sandbox read_home_subdirs entry '{subdir}'"
            );
            ensure!(
                seen_home_subdirs.insert(subdir.as_str()),
                "duplicate sandbox read_home_subdirs entry '{subdir}'"
            );
        }
        let has_net = self.permissions.contains(&PluginPermission::NetHttp);
        if has_net {
            ensure!(
                !self.sandbox.allow_http_domains.is_empty(),
                "net.http permission requires at least one sandbox.allow_http_domains entry"
            );
        } else {
            ensure!(
                self.sandbox.allow_http_domains.is_empty(),
                "sandbox.allow_http_domains requires net.http permission"
            );
        }
        Ok(())
    }

    fn validate_services(&self) -> Result<()> {
        ensure!(
            self.provides.len() <= MAX_SERVICES_PER_PLUGIN,
            "too many provided services"
        );
        for service in &self.provides {
            ensure!(
                valid_service_id(service),
                "invalid provided service id '{}'",
                service
            );
        }

        ensure!(
            self.requires.len() <= MAX_SERVICES_PER_PLUGIN,
            "too many required services"
        );
        for service in &self.requires {
            ensure!(
                valid_service_id(service),
                "invalid required service id '{}'",
                service
            );
        }

        if let Some(overlap) = self.provides.intersection(&self.requires).next() {
            anyhow::bail!("plugin cannot both provide and require '{overlap}'");
        }
        Ok(())
    }

    fn validate_entrypoint(&self) -> Result<()> {
        match self.runtime {
            PluginRuntime::Native => {
                ensure!(
                    self.entrypoint.wasm.is_none(),
                    "native plugin entrypoint must not specify wasm module"
                );
                let paths = [
                    self.entrypoint.unix.as_deref(),
                    self.entrypoint.windows.as_deref(),
                    self.entrypoint.macos_app.as_deref(),
                ];
                ensure!(
                    paths.iter().any(Option::is_some),
                    "plugin entrypoint must specify at least one platform path"
                );
                for candidate in paths.into_iter().flatten() {
                    ensure!(
                        valid_relative_subpath(candidate),
                        "unsafe plugin entrypoint path '{}'",
                        candidate
                    );
                }
                ensure!(self.entrypoint.args.len() <= 16, "too many entrypoint args");
                for arg in &self.entrypoint.args {
                    ensure!(
                        !arg.is_empty() && arg.len() <= 128 && !arg.chars().any(char::is_control),
                        "invalid entrypoint arg"
                    );
                }
            }
            PluginRuntime::Wasm => {
                let wasm = self
                    .entrypoint
                    .wasm
                    .as_deref()
                    .context("wasm plugin entrypoint must specify wasm module path")?;
                ensure!(
                    valid_relative_subpath(wasm),
                    "unsafe wasm entrypoint path '{}'",
                    wasm
                );
                ensure!(
                    wasm.ends_with(".wasm"),
                    "wasm entrypoint '{}' must end with .wasm",
                    wasm
                );
                ensure!(
                    self.entrypoint.unix.is_none()
                        && self.entrypoint.windows.is_none()
                        && self.entrypoint.macos_app.is_none(),
                    "wasm plugin entrypoint must not specify native platform paths"
                );
                ensure!(
                    self.entrypoint.args.is_empty(),
                    "wasm plugin entrypoint must not specify native args"
                );
            }
        }
        Ok(())
    }

    fn validate_contributions(&self) -> Result<()> {
        if let Some(settings) = &self.contributions.settings {
            ensure!(
                valid_bounded_text(&settings.category, 64),
                "invalid settings category"
            );
            ensure!(
                valid_bounded_text(&settings.description, 256),
                "invalid settings description"
            );
            ensure!(
                valid_item_id(&settings.open_action),
                "invalid settings open_action"
            );
            if let Some(label) = &settings.open_label {
                ensure!(valid_bounded_text(label, 64), "invalid settings open_label");
            }
        }

        ensure!(
            self.contributions.commands.len() <= 16,
            "too many command contributions"
        );
        for cmd in &self.contributions.commands {
            ensure!(valid_command_id(&cmd.id), "invalid command id");
            ensure!(valid_command_title(&cmd.title), "invalid command title");
            if let Some(action) = &cmd.action {
                ensure!(valid_command_id(action), "invalid command action id");
            }
        }

        ensure!(
            self.contributions.panes.len() <= MAX_PANES_PER_PLUGIN_MANIFEST,
            "too many pane contributions (max {MAX_PANES_PER_PLUGIN_MANIFEST})"
        );
        if !self.contributions.panes.is_empty() {
            ensure!(
                self.kind.contains(&PluginKind::Pane),
                "pane contributions require pane kind"
            );
        }
        let mut seen_view_kinds = BTreeSet::new();
        for pane in &self.contributions.panes {
            ensure!(
                valid_view_kind(&pane.view_kind),
                "invalid pane contribution view_kind '{}'",
                pane.view_kind
            );
            ensure!(
                seen_view_kinds.insert(pane.view_kind.as_str()),
                "duplicate pane contribution view_kind '{}'",
                pane.view_kind
            );
            ensure!(
                valid_plugin_pane_title(&pane.title),
                "invalid pane contribution title"
            );
            if let Some(icon) = &pane.icon {
                ensure!(valid_item_id(icon), "invalid pane contribution icon id");
            }
        }

        ensure!(
            self.contributions.companion_panes.len() <= MAX_PANES_PER_PLUGIN_MANIFEST,
            "too many companion_panes contributions (max {MAX_PANES_PER_PLUGIN_MANIFEST})"
        );
        for companion in &self.contributions.companion_panes {
            ensure!(
                valid_plugin_id(&companion.plugin_id),
                "invalid companion pane plugin_id '{}'",
                companion.plugin_id
            );
            ensure!(
                valid_view_kind(&companion.view_kind),
                "invalid companion pane view_kind '{}'",
                companion.view_kind
            );
        }

        ensure!(
            self.contributions.mcp_services.len() <= MAX_SERVICES_PER_PLUGIN,
            "too many mcp_services contributions"
        );
        for service in &self.contributions.mcp_services {
            ensure!(
                valid_service_id(service),
                "invalid mcp_services id '{}'",
                service
            );
            ensure!(
                self.provides.contains(service),
                "mcp_services contribution '{}' must also be declared in provides",
                service
            );
        }
        Ok(())
    }
}

fn valid_bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn valid_home_subdir(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 128
        || value.starts_with('/')
        || value.ends_with('/')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return false;
    }
    let segments: Vec<&str> = value.split('/').collect();
    if segments.is_empty() || segments.len() > 3 {
        return false;
    }
    if segments.iter().any(|seg| {
        seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    }) {
        return false;
    }
    let normalized = value.to_ascii_lowercase();
    let denied_prefixes = [
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        ".docker",
        ".pki",
        ".password-store",
        ".netrc",
        ".git-credentials",
        ".config/corvid",
    ];
    !denied_prefixes
        .iter()
        .any(|denied| normalized == *denied || normalized.starts_with(&format!("{denied}/")))
}

pub(crate) fn valid_relative_subpath(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 256 || raw.chars().any(char::is_control) {
        return false;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample_agent_deck_json() -> &'static str {
        r#"{
            "schema_version": 1,
            "id": "corvid.agent-deck",
            "name": "Agent Deck",
            "version": "0.13.3",
            "publisher": "corvid",
            "trust": "bundled",
            "kind": ["ui-surface", "background-service"],
            "min_corvid_version": "0.13.0",
            "entrypoint": {
                "unix": "corvid-agent-deck",
                "windows": "corvid-agent-deck.exe",
                "macos_app": "Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck",
                "args": ["--plugin-host"]
            },
            "permissions": [
                "read.hosts",
                "read.terminals",
                "action.focus",
                "ui.settings",
                "ui.commands",
                "ui.surface"
            ],
            "contributions": {
                "settings": {
                    "category": "Agents",
                    "description": "Manage the floating Agent Deck window.",
                    "open_action": "open_surface"
                },
                "commands": [
                    { "id": "open-agents", "title": "Open Agent Deck" }
                ]
            }
        }"#
    }

    #[test]
    fn loads_valid_agent_deck_manifest_and_forces_trust_from_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.json");
        std::fs::write(&path, sample_agent_deck_json()).unwrap();

        let bundled = PluginManifest::load_from_file(&path, PluginTrust::Bundled).unwrap();
        assert_eq!(bundled.id, "corvid.agent-deck");
        assert_eq!(bundled.trust, PluginTrust::Bundled);

        // Even if the JSON claims "bundled", loading from a user dir forces User trust.
        let user = PluginManifest::load_from_file(&path, PluginTrust::User).unwrap();
        assert_eq!(user.trust, PluginTrust::User);
    }

    #[test]
    fn rejects_forbidden_permissions_and_path_traversal_while_implying_ui_permissions() {
        let dir = tempfile::tempdir().unwrap();

        let forbidden = sample_agent_deck_json().replace(r#""ui.surface""#, r#""pty.write""#);
        let p1 = dir.path().join("forbidden.json");
        std::fs::write(&p1, forbidden).unwrap();
        assert!(PluginManifest::load_from_file(&p1, PluginTrust::User).is_err());

        let traversal = sample_agent_deck_json().replace("corvid-agent-deck", "../evil");
        let p2 = dir.path().join("traversal.json");
        std::fs::write(&p2, traversal).unwrap();
        assert!(PluginManifest::load_from_file(&p2, PluginTrust::User).is_err());

        let omitted_trust_and_ui = sample_agent_deck_json()
            .replace(r#""trust": "bundled","#, "")
            .replace(
                r#""ui.settings",
                "ui.commands",
                "ui.surface""#,
                "",
            )
            .replace(r#""action.focus","#, r#""action.focus""#);
        let p3 = dir.path().join("implied-ui.json");
        std::fs::write(&p3, omitted_trust_and_ui).unwrap();
        let loaded = PluginManifest::load_from_file(&p3, PluginTrust::User).unwrap();
        assert_eq!(loaded.trust, PluginTrust::User);
        assert!(loaded.permissions.contains(&PluginPermission::UiSettings));
        assert!(loaded.permissions.contains(&PluginPermission::UiCommands));
        assert!(loaded.permissions.contains(&PluginPermission::UiSurface));
    }

    #[test]
    fn supports_scope_checks_local_remote_and_unspecified() {
        let mut manifest: PluginManifest = serde_json::from_str(sample_agent_deck_json()).unwrap();
        assert!(manifest.supports_scope(PluginScope::Local));
        assert!(manifest.supports_scope(PluginScope::Remote));

        manifest.scope = BTreeSet::from([PluginScope::Local]);
        assert!(manifest.supports_scope(PluginScope::Local));
        assert!(!manifest.supports_scope(PluginScope::Remote));

        manifest.scope = BTreeSet::from([PluginScope::Remote]);
        assert!(!manifest.supports_scope(PluginScope::Local));
        assert!(manifest.supports_scope(PluginScope::Remote));

        manifest.scope = BTreeSet::from([PluginScope::Local, PluginScope::Remote]);
        assert!(manifest.supports_scope(PluginScope::Local));
        assert!(manifest.supports_scope(PluginScope::Remote));
    }

    #[test]
    fn validates_provides_requires_commands_and_phase4a_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            PluginManifest::load_from_file(&p, PluginTrust::User)
        };

        let valid_provider = r#"{
            "schema_version": 1,
            "id": "corvid.ai-agents",
            "name": "AI Agents",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "ai-agents" },
            "provides": ["ai.agents.v1", "ai.sessions.v1"],
            "permissions": ["service.provide", "action.launch_pane", "action.restore_session", "ui.commands"],
            "contributions": {
                "commands": [
                    { "id": "launch-claude", "title": "Launch Claude Code", "action": "launch-claude" }
                ],
                "mcp_services": ["ai.agents.v1"]
            }
        }"#;
        let parsed = write("valid-provider.json", valid_provider).unwrap();
        assert!(parsed.provides.contains("ai.agents.v1"));
        assert!(parsed.contributions.mcp_services.contains("ai.agents.v1"));
        assert_eq!(parsed.contributions.commands[0].id, "launch-claude");

        // mcp_services entry not declared in provides must fail.
        assert!(
            write(
                "undeclared-mcp-service.json",
                &valid_provider.replace(
                    r#""mcp_services": ["ai.agents.v1"]"#,
                    r#""mcp_services": ["other.service.v1"]"#,
                ),
            )
            .is_err()
        );

        // Omitting service.provide implies it from `provides`.
        let implied_provider = write(
            "implied-provide-perm.json",
            &valid_provider.replace(r#""service.provide", "#, ""),
        )
        .unwrap();
        assert!(
            implied_provider
                .permissions
                .contains(&PluginPermission::ServiceProvide)
        );

        // Omitting service.consume implies it from `requires`.
        let valid_consumer = r#"{
            "schema_version": 1,
            "id": "corvid.consumer",
            "name": "Consumer",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "consumer" },
            "requires": ["ai.agents.v1"],
            "permissions": []
        }"#;
        let parsed_consumer = write("valid-consumer.json", valid_consumer).unwrap();
        assert_eq!(parsed_consumer.trust, PluginTrust::User);
        assert!(
            parsed_consumer
                .permissions
                .contains(&PluginPermission::ServiceConsume)
        );

        // Self-dependency rejected.
        let self_dep = r#"{
            "schema_version": 1,
            "id": "corvid.self",
            "name": "Self",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "self" },
            "provides": ["ai.agents.v1"],
            "requires": ["ai.agents.v1"],
            "permissions": ["service.provide", "service.consume"]
        }"#;
        assert!(write("self-dep.json", self_dep).is_err());

        // Forbidden permissions remain rejected.
        for forbidden in ["pty.write", "approve", "shell.exec"] {
            assert!(
                write(
                    &format!("forbidden-{forbidden}.json"),
                    &valid_consumer.replace(
                        r#""permissions": []"#,
                        &format!(r#""permissions": ["{forbidden}"]"#)
                    ),
                )
                .is_err()
            );
        }

        // Sandbox validation: ui-surface profile requires ui-surface kind.
        let strict_ui_mismatch = valid_consumer.replace(
            r#""permissions": []"#,
            r#""permissions": [], "sandbox": { "profile": "ui-surface" }"#,
        );
        assert!(write("ui-profile-mismatch.json", &strict_ui_mismatch).is_err());

        // Sandbox validation: net.http requires non-empty allow_http_domains.
        let missing_domains =
            valid_consumer.replace(r#""permissions": []"#, r#""permissions": ["net.http"]"#);
        assert!(write("missing-http-domains.json", &missing_domains).is_err());

        // Sandbox validation: allow_http_domains requires net.http permission.
        let extra_domains = valid_consumer.replace(
            r#""permissions": []"#,
            r#""permissions": [], "sandbox": { "allow_http_domains": ["api.github.com"] }"#,
        );
        assert!(write("extra-http-domains.json", &extra_domains).is_err());

        // Sandbox validation: valid net.http + allow_http_domains succeeds.
        let valid_http = valid_consumer.replace(
            r#""permissions": []"#,
            r#""permissions": ["net.http"], "sandbox": { "allow_http_domains": ["api.github.com"] }"#,
        );
        let parsed = write("valid-http.json", &valid_http).unwrap();
        assert_eq!(parsed.effective_sandbox_profile(), SandboxProfile::Strict);
        assert_eq!(parsed.sandbox.allow_http_domains, vec!["api.github.com"]);

        // Sandbox validation: > MAX_HTTP_DOMAINS_PER_PLUGIN rejected.
        let nine_domains: Vec<String> = (0..9).map(|i| format!(r#""d{i}.example.com""#)).collect();
        let too_many_domains = valid_consumer.replace(
            r#""permissions": []"#,
            &format!(
                r#""permissions": ["net.http"], "sandbox": {{ "allow_http_domains": [{}] }}"#,
                nine_domains.join(", ")
            ),
        );
        assert!(write("too-many-http-domains.json", &too_many_domains).is_err());

        // min_corvid_version > current crate version rejected.
        let future_min = valid_consumer.replace(
            r#""min_corvid_version": "0.15.0""#,
            r#""min_corvid_version": "99.0.0""#,
        );
        assert!(write("future-min.json", &future_min).is_err());

        #[cfg(unix)]
        {
            let target = dir.path().join("target.json");
            std::fs::write(&target, valid_consumer).unwrap();
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(PluginManifest::load_from_file(&link, PluginTrust::User).is_err());
        }
    }

    #[test]
    fn validates_read_config_subdirs_and_workspace_bundled_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            PluginManifest::load_from_file(&p, PluginTrust::User)
        };
        let valid_json = sample_agent_deck_json().replace(
            r#""permissions": ["#,
            r#""sandbox": { "read_config_subdirs": ["providers"] }, "permissions": ["#,
        );
        let parsed = write("valid-subdir.json", &valid_json).unwrap();
        assert_eq!(parsed.sandbox.read_config_subdirs, vec!["providers"]);

        for bad in ["plugins", "../etc", "UPPER", "a/b", ""] {
            let body = sample_agent_deck_json().replace(
                r#""permissions": ["#,
                &format!(r#""sandbox": {{ "read_config_subdirs": ["{bad}"] }}, "permissions": ["#),
            );
            assert!(
                write("bad-subdir.json", &body).is_err(),
                "should reject {bad}"
            );
        }

        let dup = sample_agent_deck_json().replace(
            r#""permissions": ["#,
            r#""sandbox": { "read_config_subdirs": ["providers", "providers"] }, "permissions": ["#,
        );
        assert!(write("dup-subdir.json", &dup).is_err());

        for folder in ["agent-deck", "ai-agents", "code-guide", "code-reader"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../plugins/{folder}/plugin.json"));
            if path.is_file() {
                let bundled = PluginManifest::load_from_file(&path, PluginTrust::Bundled)
                    .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", path.display()));
                assert_eq!(bundled.trust, PluginTrust::Bundled);
                let user = PluginManifest::load_from_file(&path, PluginTrust::User)
                    .unwrap_or_else(|e| panic!("failed to load {} as user: {e:#}", path.display()));
                assert_eq!(user.trust, PluginTrust::User);
                match folder {
                    "agent-deck" => {
                        assert!(
                            bundled
                                .permissions
                                .contains(&PluginPermission::ServiceConsume)
                        );
                        assert!(bundled.permissions.contains(&PluginPermission::UiSettings));
                        assert!(bundled.permissions.contains(&PluginPermission::UiCommands));
                        assert!(bundled.permissions.contains(&PluginPermission::UiSurface));
                    }
                    "ai-agents" => {
                        assert!(
                            bundled
                                .permissions
                                .contains(&PluginPermission::ServiceProvide)
                        );
                    }
                    "code-guide" => {
                        assert!(
                            bundled
                                .permissions
                                .contains(&PluginPermission::ServiceProvide)
                        );
                        assert!(bundled.permissions.contains(&PluginPermission::UiPane));
                    }
                    "code-reader" => {
                        assert!(bundled.permissions.contains(&PluginPermission::UiPane));
                        assert!(bundled.permissions.contains(&PluginPermission::UiCommands));
                        assert!(
                            bundled
                                .permissions
                                .contains(&PluginPermission::ServiceConsume)
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn validates_pane_kind_offscreen_profile_and_contributions() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            PluginManifest::load_from_file(&p, PluginTrust::User)
        };

        let valid = r#"{
            "schema_version": 1,
            "id": "corvid.code-reader",
            "name": "Code Reader",
            "version": "0.23.3",
            "publisher": "corvid",
            "kind": ["pane"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "code-reader" },
            "permissions": [],
            "contributions": {
                "panes": [{ "view_kind": "code_reader", "title": "Code Reader", "icon": "book-open" }]
            }
        }"#;
        let parsed = write("valid-pane.json", valid).unwrap();
        assert_eq!(
            parsed.effective_sandbox_profile(),
            SandboxProfile::OffscreenPane
        );
        assert!(parsed.permissions.contains(&PluginPermission::UiPane));

        let companion_user = r#"{
            "schema_version": 1,
            "id": "community.guide",
            "name": "Guide",
            "version": "0.24.4",
            "publisher": "community",
            "kind": ["background-service"],
            "min_corvid_version": "0.23.0",
            "entrypoint": { "unix": "guide" },
            "permissions": [],
            "contributions": {
                "companion_panes": [{ "plugin_id": "corvid.code-reader", "view_kind": "code_reader" }]
            }
        }"#;
        let parsed_companion = write("companion-user.json", companion_user).unwrap();
        assert_eq!(parsed_companion.trust, PluginTrust::User);
        assert!(
            parsed_companion
                .permissions
                .contains(&PluginPermission::UiPane)
        );

        let missing_pane_kind =
            valid.replace(r#""kind": ["pane"]"#, r#""kind": ["background-service"]"#);
        assert!(write("missing-pane-kind.json", &missing_pane_kind).is_err());

        let bad_profile = valid.replace(
            r#""kind": ["pane"]"#,
            r#""kind": ["background-service"], "sandbox": { "profile": "offscreen-pane" }"#,
        );
        assert!(write("bad-profile.json", &bad_profile).is_err());

        let dup_view = valid.replace(
            r#"[{ "view_kind": "code_reader", "title": "Code Reader", "icon": "book-open" }]"#,
            r#"[{ "view_kind": "code_reader", "title": "One" }, { "view_kind": "code_reader", "title": "Two" }]"#,
        );
        assert!(write("dup-view.json", &dup_view).is_err());
    }

    #[test]
    fn validates_read_home_subdirs_and_rejects_sensitive_or_traversal_paths() {
        let dir = tempfile::tempdir().unwrap();

        let valid = sample_agent_deck_json().replace(
            r#""permissions": ["#,
            r#""sandbox": { "read_home_subdirs": [".claude/sessions", ".codex"] }, "permissions": ["#,
        );
        let valid_path = dir.path().join("valid-home.json");
        std::fs::write(&valid_path, valid).unwrap();
        let parsed = PluginManifest::load_from_file(&valid_path, PluginTrust::User).unwrap();
        assert_eq!(
            parsed.sandbox.read_home_subdirs,
            vec![".claude/sessions", ".codex"]
        );

        for bad in [
            "../secret",
            "/etc",
            ".ssh",
            ".ssh/keys",
            ".gnupg",
            ".aws",
            ".config/corvid",
            "a/b/c/d",
        ] {
            let bad_json = sample_agent_deck_json().replace(
                r#""permissions": ["#,
                &format!(r#""sandbox": {{ "read_home_subdirs": ["{bad}"] }}, "permissions": ["#),
            );
            let bad_path = dir.path().join("bad-home.json");
            std::fs::write(&bad_path, bad_json).unwrap();
            assert!(
                PluginManifest::load_from_file(&bad_path, PluginTrust::User).is_err(),
                "expected invalid read_home_subdirs '{bad}' to be rejected"
            );
        }

        let dup_json = sample_agent_deck_json().replace(
            r#""permissions": ["#,
            r#""sandbox": { "read_home_subdirs": [".codex", ".codex"] }, "permissions": ["#,
        );
        let dup_path = dir.path().join("dup-home.json");
        std::fs::write(&dup_path, dup_json).unwrap();
        assert!(PluginManifest::load_from_file(&dup_path, PluginTrust::User).is_err());
    }

    #[test]
    fn validates_wasm_runtime_manifest_and_rejects_invalid_combinations() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            PluginManifest::load_from_file(&p, PluginTrust::User)
        };

        let valid = r#"{
            "schema_version": 1,
            "id": "corvid.ai-agents",
            "name": "AI Agents",
            "version": "0.2.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "runtime": "wasm",
            "min_corvid_version": "0.26.0",
            "entrypoint": { "wasm": "corvid-ai-agents.wasm" },
            "sandbox": { "read_config_subdirs": ["providers"] },
            "permissions": ["read.hosts", "storage.private"]
        }"#;
        let parsed = write("valid-wasm.json", valid).unwrap();
        assert_eq!(parsed.runtime, PluginRuntime::Wasm);
        assert_eq!(
            parsed.entrypoint.wasm.as_deref(),
            Some("corvid-ai-agents.wasm")
        );

        let missing_wasm = valid.replace(r#""wasm": "corvid-ai-agents.wasm""#, "");
        assert!(write("missing-wasm.json", &missing_wasm).is_err());

        let bad_ext = valid.replace("corvid-ai-agents.wasm", "corvid-ai-agents.exe");
        assert!(write("bad-ext.json", &bad_ext).is_err());

        let traversal = valid.replace("corvid-ai-agents.wasm", "../evil.wasm");
        assert!(write("traversal-wasm.json", &traversal).is_err());

        let with_native = valid.replace(
            r#""wasm": "corvid-ai-agents.wasm""#,
            r#""wasm": "corvid-ai-agents.wasm", "unix": "bin""#,
        );
        assert!(write("with-native.json", &with_native).is_err());

        let with_args = valid.replace(
            r#""wasm": "corvid-ai-agents.wasm""#,
            r#""wasm": "corvid-ai-agents.wasm", "args": ["--flag"]"#,
        );
        assert!(write("with-args.json", &with_args).is_err());

        let ui_surface = valid.replace(
            r#""kind": ["background-service"]"#,
            r#""kind": ["ui-surface"]"#,
        );
        assert!(write("ui-surface-wasm.json", &ui_surface).is_err());

        let offscreen_profile =
            valid.replace(r#""kind": ["background-service"]"#, r#""kind": ["pane"]"#);
        assert!(
            write(
                "offscreen-wasm.json",
                &offscreen_profile.replace(
                    r#""read_config_subdirs": ["providers"]"#,
                    r#""profile": "offscreen-pane""#
                )
            )
            .is_err()
        );

        let native_with_wasm = r#"{
            "schema_version": 1,
            "id": "corvid.native",
            "name": "Native",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "min_corvid_version": "0.26.0",
            "entrypoint": { "unix": "bin", "wasm": "mod.wasm" }
        }"#;
        assert!(write("native-with-wasm.json", native_with_wasm).is_err());
    }
}
