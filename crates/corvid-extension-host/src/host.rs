use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use corvid_protocol::{valid_item_id, valid_plugin_id};

use crate::builtin::{
    AGENT_DECK_OPEN_ACTION, AGENT_DECK_PLUGIN_ID, AGENT_DECK_TOOLBAR_ITEM_ID,
    builtin_agent_deck_manifest,
};
use crate::discovery::{
    DiscoveredPlugin, default_plugin_dirs, discover_in_dirs, primary_user_plugins_dir,
};
use crate::manifest::{PluginScope, PluginTrust};
use crate::permissions::PluginPermission;
use crate::state::PluginStoreState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionOrigin {
    Toolbar,
    Command,
    Settings,
    Surface,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolbarItemState {
    pub plugin_id: String,
    pub item_id: String,
    pub label: String,
    pub badge_count: u32,
    pub highlighted: bool,
    pub action_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsEntryState {
    pub plugin_id: String,
    pub plugin_name: String,
    pub trust: PluginTrust,
    pub category: String,
    pub description: String,
    pub open_label: String,
    pub action_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandEntryState {
    pub plugin_id: String,
    pub command_id: String,
    pub title: String,
    pub action_id: String,
}

#[derive(Clone, Default)]
pub struct ExtensionRegistry {
    plugins: Vec<DiscoveredPlugin>,
    disabled: BTreeSet<String>,
    toolbar_items: Vec<ToolbarItemState>,
    settings_entries: Vec<SettingsEntryState>,
    command_entries: Vec<CommandEntryState>,
}

impl ExtensionRegistry {
    pub fn discover_default(current_exe: Option<&Path>) -> Self {
        let (bundled, user) = default_plugin_dirs(current_exe);
        let mut plugins = discover_in_dirs(&bundled, &user);
        if !plugins
            .iter()
            .any(|plugin| plugin.manifest.id == AGENT_DECK_PLUGIN_ID)
        {
            plugins.insert(
                0,
                DiscoveredPlugin {
                    manifest: builtin_agent_deck_manifest(),
                    root_dir: PathBuf::new(),
                    executable: None,
                },
            );
        }
        let disabled = primary_user_plugins_dir()
            .ok()
            .and_then(|dir| PluginStoreState::load(&dir).ok())
            .map(|state| state.disabled)
            .unwrap_or_default();
        Self::from_discovered_with_disabled(plugins, disabled)
    }

    pub fn discover_for_scope(current_exe: Option<&Path>, scope: PluginScope) -> Self {
        let (bundled, user) = default_plugin_dirs(current_exe);
        let state_dir = primary_user_plugins_dir().ok();
        Self::discover_in_dirs_for_scope(&bundled, &user, state_dir.as_deref(), scope)
    }

    pub fn discover_in_dirs_for_scope(
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
        scope: PluginScope,
    ) -> Self {
        let mut plugins: Vec<DiscoveredPlugin> = discover_in_dirs(bundled_dirs, user_dirs)
            .into_iter()
            .filter(|plugin| plugin.manifest.supports_scope(scope))
            .collect();
        if scope == PluginScope::Local
            && !plugins
                .iter()
                .any(|plugin| plugin.manifest.id == AGENT_DECK_PLUGIN_ID)
        {
            plugins.insert(
                0,
                DiscoveredPlugin {
                    manifest: builtin_agent_deck_manifest(),
                    root_dir: PathBuf::new(),
                    executable: None,
                },
            );
        }
        let disabled = state_dir
            .and_then(|dir| PluginStoreState::load(dir).ok())
            .map(|state| state.disabled)
            .unwrap_or_default();
        Self::from_discovered_with_disabled(plugins, disabled)
    }

    pub fn from_discovered(plugins: Vec<DiscoveredPlugin>) -> Self {
        Self::from_discovered_with_disabled(plugins, BTreeSet::new())
    }

    pub fn from_discovered_with_disabled(
        plugins: Vec<DiscoveredPlugin>,
        disabled: BTreeSet<String>,
    ) -> Self {
        let mut toolbar_items = Vec::new();
        let mut settings_entries = Vec::new();
        let mut command_entries = Vec::new();

        for plugin in &plugins {
            let manifest = &plugin.manifest;
            if manifest.trust != PluginTrust::Bundled && disabled.contains(&manifest.id) {
                continue;
            }
            for item in &manifest.contributions.toolbar {
                toolbar_items.push(ToolbarItemState {
                    plugin_id: manifest.id.clone(),
                    item_id: item.id.clone(),
                    label: item.default_label.clone(),
                    badge_count: 0,
                    highlighted: false,
                    action_id: item.action.clone(),
                });
            }
            if let Some(settings) = &manifest.contributions.settings {
                settings_entries.push(SettingsEntryState {
                    plugin_id: manifest.id.clone(),
                    plugin_name: manifest.name.clone(),
                    trust: manifest.trust,
                    category: settings.category.clone(),
                    description: settings.description.clone(),
                    open_label: settings
                        .open_label
                        .clone()
                        .unwrap_or_else(|| format!("Open {}", settings.category)),
                    action_id: settings.open_action.clone(),
                });
            }
            for cmd in &manifest.contributions.commands {
                command_entries.push(CommandEntryState {
                    plugin_id: manifest.id.clone(),
                    command_id: cmd.id.clone(),
                    title: cmd.title.clone(),
                    action_id: cmd.action.clone().unwrap_or_else(|| cmd.id.clone()),
                });
            }
        }

        Self {
            plugins,
            disabled,
            toolbar_items,
            settings_entries,
            command_entries,
        }
    }

    pub fn plugins(&self) -> &[DiscoveredPlugin] {
        &self.plugins
    }

    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        self.plugins.iter().any(|plugin| {
            plugin.manifest.id == plugin_id
                && (plugin.manifest.trust == PluginTrust::Bundled
                    || !self.disabled.contains(plugin_id))
        })
    }

    pub fn has_permission(&self, plugin_id: &str, permission: PluginPermission) -> bool {
        self.is_enabled(plugin_id)
            && self
                .plugins
                .iter()
                .find(|plugin| plugin.manifest.id == plugin_id)
                .is_some_and(|plugin| plugin.manifest.permissions.contains(&permission))
    }

    pub fn upsert_toolbar_item(&mut self, item: ToolbarItemState) -> Result<()> {
        ensure!(valid_plugin_id(&item.plugin_id), "invalid plugin_id");
        ensure!(valid_item_id(&item.item_id), "invalid item_id");
        ensure!(valid_item_id(&item.action_id), "invalid action_id");
        ensure!(
            !item.label.is_empty()
                && item.label.len() <= 64
                && !item.label.chars().any(char::is_control),
            "invalid toolbar label"
        );
        self.require_permission(&item.plugin_id, PluginPermission::UiToolbar)?;

        if let Some(existing) = self.toolbar_items.iter_mut().find(|existing| {
            existing.plugin_id == item.plugin_id && existing.item_id == item.item_id
        }) {
            *existing = item;
        } else {
            self.toolbar_items.push(item);
        }
        Ok(())
    }

    pub fn remove_toolbar_item(&mut self, plugin_id: &str, item_id: &str) -> Result<bool> {
        self.require_permission(plugin_id, PluginPermission::UiToolbar)?;
        let before = self.toolbar_items.len();
        self.toolbar_items
            .retain(|item| !(item.plugin_id == plugin_id && item.item_id == item_id));
        Ok(self.toolbar_items.len() != before)
    }

    pub fn sync_agent_deck_badge(&mut self, needs_input: u32) {
        let _ = self.upsert_toolbar_item(ToolbarItemState {
            plugin_id: AGENT_DECK_PLUGIN_ID.into(),
            item_id: AGENT_DECK_TOOLBAR_ITEM_ID.into(),
            label: if needs_input > 0 {
                format!("Agents · {needs_input} need input")
            } else {
                "Agents".into()
            },
            badge_count: needs_input,
            highlighted: needs_input > 0,
            action_id: AGENT_DECK_OPEN_ACTION.into(),
        });
    }

    pub fn authorize_focus(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::ActionFocus)
    }

    pub fn authorize_surface(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::UiSurface)
    }

    pub fn authorize_action(&self, plugin_id: &str, origin: ActionOrigin) -> Result<()> {
        let required = match origin {
            ActionOrigin::Toolbar => PluginPermission::UiToolbar,
            ActionOrigin::Command => PluginPermission::UiCommands,
            ActionOrigin::Settings => PluginPermission::UiSettings,
            ActionOrigin::Surface => PluginPermission::UiSurface,
        };
        self.require_permission(plugin_id, required)
    }

    pub fn preserve_live_toolbar_items_from(
        &mut self,
        previous: &ExtensionRegistry,
        connected_plugin_ids: &HashSet<String>,
    ) {
        for plugin_id in connected_plugin_ids {
            if !self.has_permission(plugin_id, PluginPermission::UiToolbar) {
                continue;
            }
            let live_items: Vec<ToolbarItemState> = previous
                .toolbar_items
                .iter()
                .filter(|item| item.plugin_id == *plugin_id)
                .cloned()
                .collect();
            if live_items.is_empty() {
                continue;
            }
            self.toolbar_items
                .retain(|item| item.plugin_id != *plugin_id);
            self.toolbar_items.extend(live_items);
        }
    }

    pub fn toolbar_items(&self) -> &[ToolbarItemState] {
        &self.toolbar_items
    }

    pub fn settings_entries(&self) -> &[SettingsEntryState] {
        &self.settings_entries
    }

    pub fn command_entries(&self) -> &[CommandEntryState] {
        &self.command_entries
    }

    fn require_permission(&self, plugin_id: &str, permission: PluginPermission) -> Result<()> {
        let plugin = self
            .plugins
            .iter()
            .find(|plugin| plugin.manifest.id == plugin_id)
            .with_context(|| format!("unknown plugin '{plugin_id}'"))?;
        ensure!(
            plugin.manifest.trust == PluginTrust::Bundled || !self.disabled.contains(plugin_id),
            "plugin '{plugin_id}' is disabled"
        );
        ensure!(
            plugin.manifest.permissions.contains(&permission),
            "plugin '{plugin_id}' lacks required permission '{}'",
            permission.as_str()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::discover_in_dirs;
    use crate::manifest::tests::sample_agent_deck_json;

    #[test]
    fn seeds_contributions_and_enforces_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("agent-deck");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();

        let no_focus_dir = dir.path().join("minimal");
        std::fs::create_dir_all(&no_focus_dir).unwrap();
        std::fs::write(
            no_focus_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.minimal",
                "name": "Minimal",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.13.0",
                "entrypoint": { "unix": "minimal-bin" },
                "permissions": ["read.hosts"]
            }"#,
        )
        .unwrap();

        let plugins = discover_in_dirs(&[dir.path().to_path_buf()], &[]);
        let mut registry = ExtensionRegistry::from_discovered(plugins);

        assert_eq!(registry.toolbar_items().len(), 1);
        assert_eq!(registry.settings_entries().len(), 1);
        assert_eq!(registry.command_entries().len(), 1);

        registry
            .upsert_toolbar_item(ToolbarItemState {
                plugin_id: "corvid.agent-deck".into(),
                item_id: "agents-button".into(),
                label: "Agents · 2 need input".into(),
                badge_count: 2,
                highlighted: true,
                action_id: "open_surface".into(),
            })
            .unwrap();
        assert_eq!(registry.toolbar_items()[0].badge_count, 2);

        assert!(registry.authorize_focus("corvid.agent-deck").is_ok());
        assert!(registry.authorize_surface("corvid.agent-deck").is_ok());

        // Minimal plugin lacks ui.toolbar and action.focus.
        assert!(registry.authorize_focus("community.minimal").is_err());
        assert!(
            registry
                .upsert_toolbar_item(ToolbarItemState {
                    plugin_id: "community.minimal".into(),
                    item_id: "btn".into(),
                    label: "Unauthorized".into(),
                    badge_count: 0,
                    highlighted: false,
                    action_id: "act".into(),
                })
                .is_err()
        );

        assert!(
            registry
                .remove_toolbar_item("corvid.agent-deck", "agents-button")
                .unwrap()
        );
        assert!(registry.toolbar_items().is_empty());
    }

    #[test]
    fn discover_default_seeds_builtin_agent_deck_and_updates_badge() {
        let mut registry = ExtensionRegistry::discover_default(None);
        assert!(
            registry
                .plugins()
                .iter()
                .any(|plugin| plugin.manifest.id == AGENT_DECK_PLUGIN_ID)
        );
        assert_eq!(registry.toolbar_items().len(), 1);
        assert_eq!(registry.toolbar_items()[0].label, "Agents");
        assert!(!registry.toolbar_items()[0].highlighted);

        registry.sync_agent_deck_badge(3);
        assert_eq!(registry.toolbar_items()[0].label, "Agents · 3 need input");
        assert_eq!(registry.toolbar_items()[0].badge_count, 3);
        assert!(registry.toolbar_items()[0].highlighted);

        registry.sync_agent_deck_badge(0);
        assert_eq!(registry.toolbar_items()[0].label, "Agents");
        assert_eq!(registry.toolbar_items()[0].badge_count, 0);
        assert!(!registry.toolbar_items()[0].highlighted);
    }

    #[test]
    fn authorize_action_respects_origin_and_disabled_state() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("toolbar-only");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.toolbar-only",
                "name": "Toolbar Only",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "bin" },
                "permissions": ["read.agents", "ui.toolbar"],
                "contributions": {
                    "toolbar": [
                        { "id": "badge", "default_label": "Badge", "position": "right", "action": "refresh" }
                    ]
                }
            }"#,
        )
        .unwrap();

        let plugins = discover_in_dirs(&[], &[dir.path().to_path_buf()]);
        let registry = ExtensionRegistry::from_discovered(plugins.clone());
        assert!(
            registry
                .authorize_action("community.toolbar-only", ActionOrigin::Toolbar)
                .is_ok()
        );
        assert!(
            registry
                .authorize_action("community.toolbar-only", ActionOrigin::Surface)
                .is_err()
        );

        let disabled = ExtensionRegistry::from_discovered_with_disabled(
            plugins,
            BTreeSet::from(["community.toolbar-only".to_owned()]),
        );
        assert!(!disabled.has_permission("community.toolbar-only", PluginPermission::UiToolbar));
        assert!(
            disabled
                .authorize_action("community.toolbar-only", ActionOrigin::Toolbar)
                .is_err()
        );
    }

    #[test]
    fn discover_in_dirs_for_scope_filters_plugins_and_respects_state() {
        let dir = tempfile::tempdir().unwrap();
        let write_plugin = |folder: &str, id: &str, scope_json: &str| {
            let plugin_dir = dir.path().join(folder);
            std::fs::create_dir_all(&plugin_dir).unwrap();
            std::fs::write(
                plugin_dir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{id}",
                        "version": "0.1.0",
                        "publisher": "community",
                        "trust": "user",
                        "kind": ["background-service"],
                        "scope": {scope_json},
                        "min_corvid_version": "0.14.0",
                        "entrypoint": {{ "unix": "bin" }},
                        "permissions": ["read.agents"]
                    }}"#
                ),
            )
            .unwrap();
        };

        write_plugin("local-only", "community.local", r#"["local"]"#);
        write_plugin("remote-only", "community.remote", r#"["remote"]"#);
        write_plugin("both", "community.both", r#"[]"#);

        let mut state = PluginStoreState::default();
        state.set_enabled("community.both", false);
        state.save(dir.path()).unwrap();

        let remote_reg = ExtensionRegistry::discover_in_dirs_for_scope(
            &[],
            &[dir.path().to_path_buf()],
            Some(dir.path()),
            PluginScope::Remote,
        );
        let ids: Vec<&str> = remote_reg
            .plugins()
            .iter()
            .map(|p| p.manifest.id.as_str())
            .collect();
        assert!(!ids.contains(&AGENT_DECK_PLUGIN_ID));
        assert!(!ids.contains(&"community.local"));
        assert!(ids.contains(&"community.remote"));
        assert!(ids.contains(&"community.both"));
        assert!(remote_reg.is_enabled("community.remote"));
        assert!(!remote_reg.is_enabled("community.both"));
    }
}
