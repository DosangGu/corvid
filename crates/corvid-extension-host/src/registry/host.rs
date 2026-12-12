use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use corvid_protocol::{valid_item_id, valid_plugin_id};

use crate::builtin::{
    AGENT_DECK_OPEN_ACTION, AGENT_DECK_PLUGIN_ID, AGENT_DECK_TOOLBAR_ITEM_ID, AI_AGENTS_PLUGIN_ID,
    builtin_agent_deck_manifest, builtin_ai_agents_manifest,
};
use crate::discovery::{
    DiscoveredPlugin, default_plugin_dirs, discover_in_dirs, primary_user_plugins_dir,
    resolve_entrypoint,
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
    pub leader_key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DependencyPlan {
    pub ordered_plugin_ids: Vec<String>,
    pub blocked: Vec<(String, String)>,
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
        strip_user_bundled_shadows(&mut plugins, current_exe);
        hydrate_bundled_executables(&mut plugins, current_exe);
        seed_builtin_plugin(
            &mut plugins,
            current_exe,
            "agent-deck",
            builtin_agent_deck_manifest(),
        );
        seed_builtin_plugin(
            &mut plugins,
            current_exe,
            "ai-agents",
            builtin_ai_agents_manifest(),
        );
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
        let mut plugins: Vec<DiscoveredPlugin> = discover_in_dirs(&bundled, &user)
            .into_iter()
            .filter(|plugin| plugin.manifest.supports_scope(scope))
            .collect();
        strip_user_bundled_shadows(&mut plugins, current_exe);
        hydrate_bundled_executables(&mut plugins, current_exe);
        let agent_deck = builtin_agent_deck_manifest();
        if agent_deck.supports_scope(scope) {
            seed_builtin_plugin(&mut plugins, current_exe, "agent-deck", agent_deck);
        }
        let ai_agents = builtin_ai_agents_manifest();
        if ai_agents.supports_scope(scope) {
            seed_builtin_plugin(&mut plugins, current_exe, "ai-agents", ai_agents);
        }
        let disabled = state_dir
            .as_deref()
            .and_then(|dir| PluginStoreState::load(dir).ok())
            .map(|state| state.disabled)
            .unwrap_or_default();
        Self::from_discovered_with_disabled(plugins, disabled)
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
        strip_user_bundled_shadows(&mut plugins, None);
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
        let mut claimed_leader_keys = HashSet::new();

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
                let leader_key = cmd
                    .leader_key
                    .as_ref()
                    .filter(|key| claimed_leader_keys.insert((*key).clone()))
                    .cloned();
                command_entries.push(CommandEntryState {
                    plugin_id: manifest.id.clone(),
                    command_id: cmd.id.clone(),
                    title: cmd.title.clone(),
                    action_id: cmd.action.clone().unwrap_or_else(|| cmd.id.clone()),
                    leader_key,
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

    pub fn leader_commands(&self) -> Vec<&CommandEntryState> {
        self.command_entries
            .iter()
            .filter(|cmd| cmd.leader_key.is_some())
            .collect()
    }

    pub fn provider_for_service(&self, service_id: &str) -> Option<&str> {
        self.plugins
            .iter()
            .find(|plugin| {
                self.is_enabled(&plugin.manifest.id)
                    && plugin
                        .manifest
                        .permissions
                        .contains(&PluginPermission::ServiceProvide)
                    && plugin.manifest.provides.contains(service_id)
            })
            .map(|plugin| plugin.manifest.id.as_str())
    }

    pub fn can_provide_service(&self, plugin_id: &str, service_id: &str) -> bool {
        self.has_permission(plugin_id, PluginPermission::ServiceProvide)
            && self
                .plugins
                .iter()
                .find(|plugin| plugin.manifest.id == plugin_id)
                .is_some_and(|plugin| plugin.manifest.provides.contains(service_id))
    }

    pub fn can_consume_service(&self, plugin_id: &str, service_id: &str) -> bool {
        self.has_permission(plugin_id, PluginPermission::ServiceConsume)
            && self
                .plugins
                .iter()
                .find(|plugin| plugin.manifest.id == plugin_id)
                .is_some_and(|plugin| plugin.manifest.requires.contains(service_id))
    }

    pub fn enabled_dependents_of(&self, target_plugin_id: &str) -> Vec<(String, Vec<String>)> {
        crate::installer::enabled_dependents_from(
            self.plugins.iter().map(|p| {
                (
                    p.manifest.id.as_str(),
                    self.is_enabled(&p.manifest.id),
                    &p.manifest.provides,
                    &p.manifest.requires,
                )
            }),
            target_plugin_id,
        )
    }

    pub fn startup_order_for_scope(&self, scope: Option<PluginScope>) -> DependencyPlan {
        let eligible: Vec<&DiscoveredPlugin> = self
            .plugins
            .iter()
            .filter(|p| {
                self.is_enabled(&p.manifest.id)
                    && scope.is_none_or(|s| p.manifest.supports_scope(s))
            })
            .collect();

        let mut service_provider: HashMap<&str, usize> = HashMap::new();
        for (idx, plugin) in eligible.iter().enumerate() {
            if plugin
                .manifest
                .permissions
                .contains(&PluginPermission::ServiceProvide)
            {
                for svc in &plugin.manifest.provides {
                    service_provider.entry(svc.as_str()).or_insert(idx);
                }
            }
        }

        let n = eligible.len();
        let mut blocked_reason: Vec<Option<String>> = vec![None; n];
        let mut deps: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

        for (idx, plugin) in eligible.iter().enumerate() {
            for req in &plugin.manifest.requires {
                match service_provider.get(req.as_str()).copied() {
                    Some(prov_idx) if prov_idx != idx => {
                        deps[idx].push(prov_idx);
                        dependents[prov_idx].push(idx);
                    }
                    Some(_) => {}
                    None => {
                        blocked_reason[idx] = Some(format!("missing required service '{req}'"));
                        break;
                    }
                }
            }
        }

        // Propagate blocks transitively to downstream dependents.
        let mut queue: VecDeque<usize> = blocked_reason
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.is_some().then_some(i))
            .collect();
        while let Some(bad_idx) = queue.pop_front() {
            let bad_id = eligible[bad_idx].manifest.id.as_str();
            for &dep_idx in &dependents[bad_idx] {
                if blocked_reason[dep_idx].is_none() {
                    blocked_reason[dep_idx] =
                        Some(format!("required provider '{bad_id}' is unavailable"));
                    queue.push_back(dep_idx);
                }
            }
        }

        // Kahn's topological sort over unblocked nodes with deterministic registry-order tie-breaking.
        let mut in_degree = vec![0usize; n];
        for idx in 0..n {
            if blocked_reason[idx].is_some() {
                continue;
            }
            for &prov_idx in &deps[idx] {
                if blocked_reason[prov_idx].is_none() {
                    in_degree[idx] += 1;
                }
            }
        }

        let mut ready: BTreeSet<usize> = (0..n)
            .filter(|&i| blocked_reason[i].is_none() && in_degree[i] == 0)
            .collect();
        let mut ordered_plugin_ids = Vec::new();
        let mut visited = vec![false; n];

        while let Some(&idx) = ready.first() {
            ready.remove(&idx);
            visited[idx] = true;
            ordered_plugin_ids.push(eligible[idx].manifest.id.clone());
            for &dep_idx in &dependents[idx] {
                if blocked_reason[dep_idx].is_some() {
                    continue;
                }
                in_degree[dep_idx] -= 1;
                if in_degree[dep_idx] == 0 {
                    ready.insert(dep_idx);
                }
            }
        }

        let mut blocked = Vec::new();
        for idx in 0..n {
            if let Some(reason) = blocked_reason[idx].take() {
                blocked.push((eligible[idx].manifest.id.clone(), reason));
            } else if !visited[idx] {
                blocked.push((
                    eligible[idx].manifest.id.clone(),
                    "cyclic service dependency".to_owned(),
                ));
            }
        }

        DependencyPlan {
            ordered_plugin_ids,
            blocked,
        }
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

fn bundled_macos_helper_executable(
    contents: &Path,
    entrypoint: &crate::manifest::PluginEntrypoint,
) -> Option<PathBuf> {
    let app = entrypoint.macos_app.as_deref()?;
    crate::discovery::resolve_macos_app_executable(
        &contents.join("Helpers"),
        app,
        entrypoint.unix.as_deref(),
    )
}

fn bundled_plugin_executable(
    current_exe: Option<&Path>,
    folder: &str,
    entrypoint: &crate::manifest::PluginEntrypoint,
) -> Option<PathBuf> {
    current_exe.and_then(Path::parent).and_then(|exe_dir| {
        let mut candidates = vec![exe_dir.join("plugins").join(folder)];
        if let Some(contents) = exe_dir.parent() {
            candidates.push(contents.join("Resources").join("plugins").join(folder));
        }
        if let Some(found) = candidates
            .into_iter()
            .find_map(|dir| resolve_entrypoint(&dir, entrypoint))
        {
            return Some(found);
        }
        if cfg!(target_os = "macos")
            && let Some(contents) = exe_dir.parent()
            && let Some(found) = bundled_macos_helper_executable(contents, entrypoint)
        {
            return Some(found);
        }
        resolve_entrypoint(exe_dir, entrypoint)
    })
}

fn hydrate_bundled_executables(plugins: &mut [DiscoveredPlugin], current_exe: Option<&Path>) {
    let Some(exe_dir) = current_exe.and_then(Path::parent) else {
        return;
    };
    for plugin in plugins {
        if plugin.manifest.trust != PluginTrust::Bundled || plugin.executable.is_some() {
            continue;
        }
        if cfg!(target_os = "macos")
            && let Some(contents) = exe_dir.parent()
            && let Some(found) =
                bundled_macos_helper_executable(contents, &plugin.manifest.entrypoint)
        {
            plugin.executable = Some(found);
            continue;
        }
        if let Some(found) = resolve_entrypoint(exe_dir, &plugin.manifest.entrypoint) {
            plugin.executable = Some(found);
        }
    }
}

fn strip_user_bundled_shadows(plugins: &mut Vec<DiscoveredPlugin>, current_exe: Option<&Path>) {
    let ai_agents_manifest = builtin_ai_agents_manifest();
    let has_bundled_ai_agents =
        plugins.iter().any(|plugin| {
            plugin.manifest.id == AI_AGENTS_PLUGIN_ID
                && plugin.manifest.trust == PluginTrust::Bundled
        }) || bundled_plugin_executable(current_exe, "ai-agents", &ai_agents_manifest.entrypoint)
            .is_some();
    plugins.retain(|plugin| {
        if plugin.manifest.trust != PluginTrust::User {
            return true;
        }
        match plugin.manifest.id.as_str() {
            AGENT_DECK_PLUGIN_ID => false,
            AI_AGENTS_PLUGIN_ID => !has_bundled_ai_agents,
            _ => true,
        }
    });
}

fn seed_builtin_plugin(
    plugins: &mut Vec<DiscoveredPlugin>,
    current_exe: Option<&Path>,
    folder: &str,
    manifest: crate::manifest::PluginManifest,
) {
    if plugins
        .iter()
        .any(|plugin| plugin.manifest.id == manifest.id)
    {
        return;
    }
    let executable = bundled_plugin_executable(current_exe, folder, &manifest.entrypoint);
    plugins.insert(
        0,
        DiscoveredPlugin {
            manifest,
            root_dir: PathBuf::new(),
            executable,
        },
    );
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

    #[test]
    fn startup_order_resolves_dependencies_blocks_missing_or_cycles_and_dedups_leader_keys() {
        let dir = tempfile::tempdir().unwrap();
        let write_plugin = |folder: &str, json: &str| {
            let pdir = dir.path().join(folder);
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(pdir.join("plugin.json"), json).unwrap();
        };

        // Alphabetically, "a-consumer" is discovered BEFORE "b-provider".
        write_plugin(
            "a-consumer",
            r#"{
                "schema_version": 1,
                "id": "corvid.a-consumer",
                "name": "A Consumer",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "requires": ["ai.agents.v1"],
                "permissions": ["service.consume", "ui.commands"],
                "contributions": {
                    "commands": [
                        { "id": "cmd-a", "title": "Cmd A", "leader_key": "a" }
                    ]
                }
            }"#,
        );
        write_plugin(
            "b-provider",
            r#"{
                "schema_version": 1,
                "id": "corvid.b-provider",
                "name": "B Provider",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "provides": ["ai.agents.v1"],
                "permissions": ["service.provide", "ui.commands"],
                "contributions": {
                    "commands": [
                        { "id": "cmd-b", "title": "Cmd B", "leader_key": "a" }
                    ]
                }
            }"#,
        );
        write_plugin(
            "c-missing",
            r#"{
                "schema_version": 1,
                "id": "corvid.c-missing",
                "name": "C Missing",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "requires": ["nonexistent.v1"],
                "permissions": ["service.consume"]
            }"#,
        );
        write_plugin(
            "d-transitive",
            r#"{
                "schema_version": 1,
                "id": "corvid.d-transitive",
                "name": "D Transitive",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "requires": ["missing.downstream.v1"],
                "provides": ["unused.v1"],
                "permissions": ["service.consume", "service.provide"]
            }"#,
        );
        write_plugin(
            "e-cycle-1",
            r#"{
                "schema_version": 1,
                "id": "corvid.e-cycle-1",
                "name": "Cycle 1",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "provides": ["svc.one.v1"],
                "requires": ["svc.two.v1"],
                "permissions": ["service.provide", "service.consume"]
            }"#,
        );
        write_plugin(
            "f-cycle-2",
            r#"{
                "schema_version": 1,
                "id": "corvid.f-cycle-2",
                "name": "Cycle 2",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "provides": ["svc.two.v1"],
                "requires": ["svc.one.v1"],
                "permissions": ["service.provide", "service.consume"]
            }"#,
        );

        let reg =
            ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().to_path_buf()]));

        // Only the first plugin claiming leader_key "a" keeps it.
        let leaders = reg.leader_commands();
        assert_eq!(leaders.len(), 1);
        assert_eq!(leaders[0].plugin_id, "corvid.a-consumer");
        assert_eq!(leaders[0].leader_key.as_deref(), Some("a"));

        let plan = reg.startup_order_for_scope(None);
        assert_eq!(
            plan.ordered_plugin_ids,
            vec![
                "corvid.b-provider".to_owned(),
                "corvid.a-consumer".to_owned()
            ]
        );
        assert_eq!(plan.blocked.len(), 4);
        assert!(
            plan.blocked.iter().any(|(id, r)| {
                id == "corvid.c-missing" && r.contains("missing required service")
            })
        );
        assert!(plan.blocked.iter().any(|(id, r)| {
            id == "corvid.e-cycle-1" && r.contains("cyclic service dependency")
        }));
        assert!(plan.blocked.iter().any(|(id, r)| {
            id == "corvid.f-cycle-2" && r.contains("cyclic service dependency")
        }));
        assert_eq!(
            reg.enabled_dependents_of("corvid.b-provider"),
            vec![(
                "corvid.a-consumer".to_owned(),
                vec!["ai.agents.v1".to_owned()]
            )]
        );
    }

    #[test]
    fn seed_builtin_plugins_finds_packaged_sibling_and_macos_helper_executables() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("corvid-desktop");
        let ai_bin_name = if cfg!(windows) {
            "corvid-ai-agents.exe"
        } else {
            "corvid-ai-agents"
        };
        let deck_bin_name = if cfg!(windows) {
            "corvid-agent-deck.exe"
        } else {
            "corvid-agent-deck"
        };

        // 1. Packaged layout: <exe_dir>/plugins/<folder>/<bin>
        let packaged_ai_dir = dir.path().join("plugins/ai-agents");
        let packaged_deck_dir = dir.path().join("plugins/agent-deck");
        std::fs::create_dir_all(&packaged_ai_dir).unwrap();
        std::fs::create_dir_all(&packaged_deck_dir).unwrap();
        let packaged_ai_bin = packaged_ai_dir.join(ai_bin_name);
        let packaged_deck_bin = packaged_deck_dir.join(deck_bin_name);
        std::fs::write(&packaged_ai_bin, b"bin").unwrap();
        std::fs::write(&packaged_deck_bin, b"bin").unwrap();

        let mut plugins = Vec::new();
        seed_builtin_plugin(
            &mut plugins,
            Some(&exe),
            "agent-deck",
            builtin_agent_deck_manifest(),
        );
        seed_builtin_plugin(
            &mut plugins,
            Some(&exe),
            "ai-agents",
            builtin_ai_agents_manifest(),
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == AI_AGENTS_PLUGIN_ID)
                .unwrap()
                .executable
                .as_deref(),
            Some(packaged_ai_bin.as_path())
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == AGENT_DECK_PLUGIN_ID)
                .unwrap()
                .executable
                .as_deref(),
            Some(packaged_deck_bin.as_path())
        );

        // 2. Fallback sibling layout: <exe_dir>/<bin>
        std::fs::remove_dir_all(dir.path().join("plugins")).unwrap();
        let sibling_ai_bin = dir.path().join(ai_bin_name);
        let sibling_deck_bin = dir.path().join(deck_bin_name);
        std::fs::write(&sibling_ai_bin, b"bin").unwrap();
        std::fs::write(&sibling_deck_bin, b"bin").unwrap();
        let mut plugins = Vec::new();
        seed_builtin_plugin(
            &mut plugins,
            Some(&exe),
            "agent-deck",
            builtin_agent_deck_manifest(),
        );
        seed_builtin_plugin(
            &mut plugins,
            Some(&exe),
            "ai-agents",
            builtin_ai_agents_manifest(),
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == AI_AGENTS_PLUGIN_ID)
                .unwrap()
                .executable
                .as_deref(),
            Some(sibling_ai_bin.as_path())
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == AGENT_DECK_PLUGIN_ID)
                .unwrap()
                .executable
                .as_deref(),
            Some(sibling_deck_bin.as_path())
        );

        // 3. macOS Helper bundle layout: Contents/Helpers/Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck
        let contents = dir.path().join("Corvid.app/Contents");
        let helper_macos = contents.join("Helpers/Corvid Agent Deck.app/Contents/MacOS");
        std::fs::create_dir_all(&helper_macos).unwrap();
        let helper_bin = helper_macos.join("corvid-agent-deck");
        std::fs::write(&helper_bin, b"bin").unwrap();
        let deck_manifest = builtin_agent_deck_manifest();
        assert_eq!(
            bundled_macos_helper_executable(&contents, &deck_manifest.entrypoint).as_deref(),
            Some(helper_bin.as_path())
        );
    }

    #[test]
    fn strip_user_bundled_shadows_protects_bundled_plugins_from_user_shadowing() {
        let mut agent_deck_user = builtin_agent_deck_manifest();
        agent_deck_user.trust = PluginTrust::User;
        let mut ai_agents_user = builtin_ai_agents_manifest();
        ai_agents_user.trust = PluginTrust::User;
        let ai_agents_bundled = builtin_ai_agents_manifest();

        let mut plugins = vec![
            DiscoveredPlugin {
                manifest: agent_deck_user,
                root_dir: PathBuf::from("/tmp/user-deck"),
                executable: None,
            },
            DiscoveredPlugin {
                manifest: ai_agents_user,
                root_dir: PathBuf::from("/tmp/user-ai"),
                executable: None,
            },
            DiscoveredPlugin {
                manifest: ai_agents_bundled,
                root_dir: PathBuf::from("/tmp/bundled-ai"),
                executable: None,
            },
        ];
        strip_user_bundled_shadows(&mut plugins, None);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].manifest.id, AI_AGENTS_PLUGIN_ID);
        assert_eq!(plugins[0].manifest.trust, PluginTrust::Bundled);
    }
}
