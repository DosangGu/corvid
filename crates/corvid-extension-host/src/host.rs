use anyhow::{Context, Result, ensure};
use corvid_protocol::{valid_item_id, valid_plugin_id};

use crate::discovery::DiscoveredPlugin;
use crate::manifest::PluginTrust;
use crate::permissions::PluginPermission;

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

#[derive(Default)]
pub struct ExtensionRegistry {
    plugins: Vec<DiscoveredPlugin>,
    toolbar_items: Vec<ToolbarItemState>,
    settings_entries: Vec<SettingsEntryState>,
    command_entries: Vec<CommandEntryState>,
}

impl ExtensionRegistry {
    pub fn from_discovered(plugins: Vec<DiscoveredPlugin>) -> Self {
        let mut toolbar_items = Vec::new();
        let mut settings_entries = Vec::new();
        let mut command_entries = Vec::new();

        for plugin in &plugins {
            let manifest = &plugin.manifest;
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
            toolbar_items,
            settings_entries,
            command_entries,
        }
    }

    pub fn plugins(&self) -> &[DiscoveredPlugin] {
        &self.plugins
    }

    pub fn has_permission(&self, plugin_id: &str, permission: PluginPermission) -> bool {
        self.plugins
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

    pub fn authorize_focus(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::ActionFocus)
    }

    pub fn authorize_surface(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::UiSurface)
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
}
