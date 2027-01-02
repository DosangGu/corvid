//! Persistent plugin store state (`state.json`) covering enabled plugins,
//! `PluginInstallSource` update provenance, previously approved permissions
//! (for escalation re-approval on update), extra registry URLs, and per-plugin
//! `PluginGrantScope` host/workspace restrictions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::permissions::PluginPermission;

/// Current schema version for the plugin store's `state.json`.
pub const STATE_SCHEMA_VERSION: u32 = 1;
const STATE_FILE_NAME: &str = "state.json";

/// Recorded installation origin enabling update checks and permission-diff prompts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginInstallSource {
    Registry {
        registry_url: String,
        plugin_id: String,
        installed_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        installed_tag: Option<String>,
    },
    GitHubRepo {
        repo: String,
        installed_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        installed_tag: Option<String>,
    },
    Local,
}

/// Optional per-plugin target restrictions persisted in `state.json`.
///
/// Empty sets mean unrestricted within the plugin's granted permissions so
/// pre-existing `state.json` files keep their behavior unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginGrantScope {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_hosts: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_workspaces: BTreeSet<String>,
}

impl PluginGrantScope {
    pub fn is_unrestricted(&self) -> bool {
        self.allowed_hosts.is_empty() && self.allowed_workspaces.is_empty()
    }

    pub fn allows_host(&self, host_id: Uuid) -> bool {
        self.allowed_hosts.is_empty() || contains_uuid(&self.allowed_hosts, host_id)
    }

    pub fn allows_workspace(&self, workspace_id: Uuid) -> bool {
        self.allowed_workspaces.is_empty() || contains_uuid(&self.allowed_workspaces, workspace_id)
    }

    /// Returns `None` when unrestricted, or `Some(set)` when restricted to specific host UUIDs.
    pub fn allowed_host_uuids(&self) -> Option<BTreeSet<Uuid>> {
        if self.allowed_hosts.is_empty() {
            return None;
        }
        Some(
            self.allowed_hosts
                .iter()
                .filter_map(|raw| Uuid::parse_str(raw).ok())
                .collect(),
        )
    }

    fn normalized(self) -> Self {
        Self {
            allowed_hosts: normalize_uuid_set(self.allowed_hosts),
            allowed_workspaces: normalize_uuid_set(self.allowed_workspaces),
        }
    }
}

fn contains_uuid(set: &BTreeSet<String>, id: Uuid) -> bool {
    let canonical = id.to_string();
    set.contains(&canonical) || set.iter().any(|raw| Uuid::parse_str(raw).ok() == Some(id))
}

fn normalize_uuid_set(raw_set: BTreeSet<String>) -> BTreeSet<String> {
    raw_set
        .into_iter()
        .map(|raw| {
            Uuid::parse_str(raw.trim())
                .map(|id| id.to_string())
                .unwrap_or(raw)
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStoreState {
    pub schema_version: u32,
    #[serde(default)]
    pub disabled: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub grants: BTreeMap<String, PluginGrantScope>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, PluginInstallSource>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub approved_permissions: BTreeMap<String, BTreeSet<PluginPermission>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registries: Vec<String>,
}

impl Default for PluginStoreState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            disabled: BTreeSet::new(),
            grants: BTreeMap::new(),
            sources: BTreeMap::new(),
            approved_permissions: BTreeMap::new(),
            registries: Vec::new(),
        }
    }
}

impl PluginStoreState {
    pub fn state_path(user_plugins_dir: &Path) -> PathBuf {
        user_plugins_dir.join(STATE_FILE_NAME)
    }

    pub fn load(user_plugins_dir: &Path) -> Result<Self> {
        let path = Self::state_path(user_plugins_dir);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let bytes = fs::read(&path)
            .with_context(|| format!("failed to read plugin state {}", path.display()))?;
        let state: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid plugin state JSON in {}", path.display()))?;
        ensure!(
            state.schema_version == STATE_SCHEMA_VERSION,
            "unsupported plugin state schema_version {}",
            state.schema_version
        );
        Ok(state)
    }

    pub fn save(&self, user_plugins_dir: &Path) -> Result<()> {
        fs::create_dir_all(user_plugins_dir).with_context(|| {
            format!(
                "failed to create plugins directory {}",
                user_plugins_dir.display()
            )
        })?;
        let path = Self::state_path(user_plugins_dir);
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut temp = NamedTempFile::new_in(user_plugins_dir)?;
        use std::io::Write;
        temp.write_all(&bytes)?;
        temp.flush()?;
        temp.persist(&path)
            .map_err(|err| err.error)
            .with_context(|| format!("failed to persist plugin state {}", path.display()))?;
        Ok(())
    }

    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        !self.disabled.contains(plugin_id)
    }

    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) -> bool {
        if enabled {
            self.disabled.remove(plugin_id)
        } else {
            self.disabled.insert(plugin_id.to_owned())
        }
    }

    pub fn grant_scope(&self, plugin_id: &str) -> PluginGrantScope {
        self.grants.get(plugin_id).cloned().unwrap_or_default()
    }

    pub fn set_grant_scope(&mut self, plugin_id: &str, scope: PluginGrantScope) {
        let normalized = scope.normalized();
        if normalized.is_unrestricted() {
            self.grants.remove(plugin_id);
        } else {
            self.grants.insert(plugin_id.to_owned(), normalized);
        }
    }

    pub fn source(&self, plugin_id: &str) -> Option<&PluginInstallSource> {
        self.sources.get(plugin_id)
    }

    pub fn set_source(&mut self, plugin_id: &str, source: PluginInstallSource) {
        self.sources.insert(plugin_id.to_owned(), source);
    }

    pub fn approved_permissions(&self, plugin_id: &str) -> Option<&BTreeSet<PluginPermission>> {
        self.approved_permissions.get(plugin_id)
    }

    pub fn set_approved_permissions(
        &mut self,
        plugin_id: &str,
        permissions: BTreeSet<PluginPermission>,
    ) {
        self.approved_permissions
            .insert(plugin_id.to_owned(), permissions);
    }

    pub fn newly_added_permissions(
        &self,
        plugin_id: &str,
        next_permissions: &BTreeSet<PluginPermission>,
    ) -> BTreeSet<PluginPermission> {
        match self.approved_permissions.get(plugin_id) {
            Some(prev) => next_permissions.difference(prev).copied().collect(),
            None => BTreeSet::new(),
        }
    }

    pub fn remove_plugin_metadata(&mut self, plugin_id: &str) -> bool {
        let mut changed = self.disabled.remove(plugin_id);
        changed |= self.grants.remove(plugin_id).is_some();
        changed |= self.sources.remove(plugin_id).is_some();
        changed |= self.approved_permissions.remove(plugin_id).is_some();
        changed
    }

    pub fn registries(&self) -> &[String] {
        &self.registries
    }

    pub fn add_registry(&mut self, url: String) -> bool {
        if self.registries.iter().any(|existing| existing == &url) {
            return false;
        }
        self.registries.push(url);
        true
    }

    pub fn remove_registry(&mut self, url: &str) -> bool {
        let before = self.registries.len();
        self.registries.retain(|existing| existing != url);
        self.registries.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_state_defaults_to_enabled_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = PluginStoreState::load(dir.path()).unwrap();
        assert!(state.is_enabled("community.example"));

        assert!(state.set_enabled("community.example", false));
        assert!(!state.is_enabled("community.example"));
        state.save(dir.path()).unwrap();

        let reloaded = PluginStoreState::load(dir.path()).unwrap();
        assert!(!reloaded.is_enabled("community.example"));

        let mut updated = reloaded;
        assert!(updated.set_enabled("community.example", true));
        updated.save(dir.path()).unwrap();
        let final_state = PluginStoreState::load(dir.path()).unwrap();
        assert!(final_state.is_enabled("community.example"));
    }

    #[test]
    fn grant_scope_persists_and_clears_when_unrestricted() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = PluginStoreState::default();
        let host_id = Uuid::new_v4();
        let ws_id = Uuid::new_v4();
        let mut scope = PluginGrantScope::default();
        scope
            .allowed_hosts
            .insert(host_id.to_string().to_uppercase());
        scope.allowed_workspaces.insert(ws_id.to_string());
        state.set_grant_scope("community.example", scope);
        state.save(dir.path()).unwrap();

        let reloaded = PluginStoreState::load(dir.path()).unwrap();
        let loaded_scope = reloaded.grant_scope("community.example");
        assert!(loaded_scope.allows_host(host_id));
        assert!(!loaded_scope.allows_host(Uuid::new_v4()));
        assert!(loaded_scope.allows_workspace(ws_id));
        assert!(!loaded_scope.allows_workspace(Uuid::new_v4()));

        let mut cleared = reloaded;
        cleared.set_grant_scope("community.example", PluginGrantScope::default());
        assert!(!cleared.grants.contains_key("community.example"));
    }

    #[test]
    fn install_sources_approved_permissions_and_registries_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        // Legacy state.json without new fields loads cleanly.
        std::fs::write(
            PluginStoreState::state_path(dir.path()),
            r#"{"schema_version":1,"disabled":["a.b"]}"#,
        )
        .unwrap();
        let mut state = PluginStoreState::load(dir.path()).unwrap();
        assert!(!state.is_enabled("a.b"));
        assert!(state.registries().is_empty());

        state.set_source(
            "community.example",
            PluginInstallSource::Registry {
                registry_url: "https://example.com/registry.json".into(),
                plugin_id: "community.example".into(),
                installed_version: "0.1.0".into(),
                installed_tag: Some("v0.1.0".into()),
            },
        );
        state.set_approved_permissions(
            "community.example",
            BTreeSet::from([PluginPermission::ReadHosts]),
        );
        assert!(state.add_registry("https://example.com/registry.json".into()));
        assert!(!state.add_registry("https://example.com/registry.json".into()));
        state.save(dir.path()).unwrap();

        let reloaded = PluginStoreState::load(dir.path()).unwrap();
        assert_eq!(
            reloaded.registries(),
            &["https://example.com/registry.json".to_owned()]
        );
        let added = reloaded.newly_added_permissions(
            "community.example",
            &BTreeSet::from([PluginPermission::ReadHosts, PluginPermission::ReadTerminals]),
        );
        assert_eq!(added, BTreeSet::from([PluginPermission::ReadTerminals]));
        assert!(reloaded.source("community.example").is_some());
    }
}
