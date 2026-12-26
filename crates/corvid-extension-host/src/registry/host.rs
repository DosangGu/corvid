use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use std::ffi::OsStr;

use crate::discovery::{
    DiscoveredPlugin, default_plugin_dirs, discover_in_dirs, primary_user_plugins_dir,
    resolve_entrypoint,
};
use crate::manifest::{PluginScope, PluginTrust};
use crate::permissions::{PermissionTargetScope, PluginPermission};
use crate::state::{PluginGrantScope, PluginStoreState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionOrigin {
    Command,
    Settings,
    Surface,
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
    pub plugin_name: String,
    pub command_id: String,
    pub title: String,
    pub action_id: String,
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
    grants: BTreeMap<String, PluginGrantScope>,
    settings_entries: Vec<SettingsEntryState>,
    command_entries: Vec<CommandEntryState>,
}

impl ExtensionRegistry {
    pub fn discover_default(current_exe: Option<&Path>) -> Self {
        let (bundled, user) = default_plugin_dirs(current_exe);
        let mut plugins = discover_in_dirs(&bundled, &user);
        hydrate_bundled_executables(&mut plugins, current_exe);
        let state = primary_user_plugins_dir()
            .ok()
            .and_then(|dir| PluginStoreState::load(&dir).ok())
            .unwrap_or_default();
        Self::from_discovered_with_state(plugins, state)
    }

    pub fn discover_for_scope(current_exe: Option<&Path>, scope: PluginScope) -> Self {
        let (bundled, user) = default_plugin_dirs(current_exe);
        let state_dir = primary_user_plugins_dir().ok();
        let mut plugins: Vec<DiscoveredPlugin> = discover_in_dirs(&bundled, &user)
            .into_iter()
            .filter(|plugin| plugin.manifest.supports_scope(scope))
            .collect();
        hydrate_bundled_executables(&mut plugins, current_exe);
        let state = state_dir
            .as_deref()
            .and_then(|dir| PluginStoreState::load(dir).ok())
            .unwrap_or_default();
        Self::from_discovered_with_state(plugins, state)
    }

    pub fn discover_in_dirs_for_scope(
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
        scope: PluginScope,
    ) -> Self {
        let plugins: Vec<DiscoveredPlugin> = discover_in_dirs(bundled_dirs, user_dirs)
            .into_iter()
            .filter(|plugin| plugin.manifest.supports_scope(scope))
            .collect();
        let state = state_dir
            .and_then(|dir| PluginStoreState::load(dir).ok())
            .unwrap_or_default();
        Self::from_discovered_with_state(plugins, state)
    }

    pub fn from_discovered(plugins: Vec<DiscoveredPlugin>) -> Self {
        Self::from_discovered_with_state(plugins, PluginStoreState::default())
    }

    pub fn from_discovered_with_disabled(
        plugins: Vec<DiscoveredPlugin>,
        disabled: BTreeSet<String>,
    ) -> Self {
        Self::from_discovered_with_state(
            plugins,
            PluginStoreState {
                disabled,
                ..PluginStoreState::default()
            },
        )
    }

    pub fn from_discovered_with_state(
        plugins: Vec<DiscoveredPlugin>,
        state: PluginStoreState,
    ) -> Self {
        let disabled = state.disabled;
        let grants = state.grants;
        let mut settings_entries = Vec::new();
        let mut command_entries = Vec::new();

        for plugin in &plugins {
            let manifest = &plugin.manifest;
            if manifest.trust != PluginTrust::Bundled && disabled.contains(&manifest.id) {
                continue;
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
                    plugin_name: manifest.name.clone(),
                    command_id: cmd.id.clone(),
                    title: cmd.title.clone(),
                    action_id: cmd.action.clone().unwrap_or_else(|| cmd.id.clone()),
                });
            }
        }

        Self {
            plugins,
            disabled,
            grants,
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

    pub fn grant_scope(&self, plugin_id: &str) -> Option<&PluginGrantScope> {
        self.grants.get(plugin_id)
    }

    pub fn effective_grant_scope(&self, plugin_id: &str) -> PluginGrantScope {
        self.grants.get(plugin_id).cloned().unwrap_or_default()
    }

    pub fn set_grant_scope(&mut self, plugin_id: &str, scope: PluginGrantScope) {
        if scope.is_unrestricted() {
            self.grants.remove(plugin_id);
        } else {
            self.grants.insert(plugin_id.to_owned(), scope);
        }
    }

    /// Authorizes both the permission capability and optional host/workspace grant scope.
    pub fn authorize_target(
        &self,
        plugin_id: &str,
        permission: PluginPermission,
        host_id: Option<Uuid>,
        workspace_id: Option<Uuid>,
    ) -> std::result::Result<(), ProtocolFault> {
        if !self.has_permission(plugin_id, permission) {
            return Err(ProtocolFault::new(
                "PermissionDenied",
                &format!("plugin lacks {} permission", permission.as_str()),
            ));
        }
        if !permission.supports_grant_scoping() {
            return Ok(());
        }
        let Some(grant) = self.grants.get(plugin_id) else {
            return Ok(());
        };
        if !grant.allowed_hosts.is_empty() {
            match host_id {
                Some(id) => {
                    if !grant.allows_host(id) {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &format!("plugin '{plugin_id}' is not authorized for host '{id}'"),
                        ));
                    }
                }
                None if permission.target_scope() != PermissionTargetScope::HostSet => {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        &format!(
                            "plugin '{plugin_id}' has a host-restricted grant and requires a resolved host target"
                        ),
                    ));
                }
                None => {}
            }
        }
        let requires_workspace_check = permission.target_scope()
            == PermissionTargetScope::Workspace
            || workspace_id.is_some()
            || matches!(
                permission,
                PluginPermission::ActionLaunchPane | PluginPermission::ActionRestoreSession
            );
        if !grant.allowed_workspaces.is_empty() && requires_workspace_check {
            match workspace_id {
                Some(id) => {
                    if !grant.allows_workspace(id) {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &format!("plugin '{plugin_id}' is not authorized for workspace '{id}'"),
                        ));
                    }
                }
                None => {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        &format!(
                            "plugin '{plugin_id}' has a workspace-restricted grant and requires a workspace target"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn authorize_focus(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::ActionFocus)
    }

    pub fn authorize_surface(&self, plugin_id: &str) -> Result<()> {
        self.require_permission(plugin_id, PluginPermission::UiSurface)
    }

    pub fn authorize_action(&self, plugin_id: &str, origin: ActionOrigin) -> Result<()> {
        let required = match origin {
            ActionOrigin::Command => PluginPermission::UiCommands,
            ActionOrigin::Settings => PluginPermission::UiSettings,
            ActionOrigin::Surface => PluginPermission::UiSurface,
        };
        self.require_permission(plugin_id, required)
    }

    pub fn settings_entries(&self) -> &[SettingsEntryState] {
        &self.settings_entries
    }

    pub fn command_entries(&self) -> &[CommandEntryState] {
        &self.command_entries
    }

    pub fn file_viewer_pane(
        &self,
    ) -> Option<(&DiscoveredPlugin, &crate::manifest::PaneContribution)> {
        let mut best: Option<(&DiscoveredPlugin, &crate::manifest::PaneContribution)> = None;
        for plugin in &self.plugins {
            if !self.is_enabled(&plugin.manifest.id)
                || !plugin
                    .manifest
                    .kind
                    .contains(&crate::manifest::PluginKind::Pane)
                || !plugin
                    .manifest
                    .permissions
                    .contains(&PluginPermission::UiPane)
                || !plugin
                    .manifest
                    .permissions
                    .contains(&PluginPermission::ReadWorkspaceFiles)
            {
                continue;
            }
            let Some(pane) = plugin
                .manifest
                .contributions
                .panes
                .iter()
                .find(|pane| pane.handles_file_links)
            else {
                continue;
            };
            let rank = (
                plugin.manifest.trust != PluginTrust::Bundled,
                plugin.manifest.id.as_str(),
            );
            let replace = match best {
                None => true,
                Some((current, _)) => {
                    rank < (
                        current.manifest.trust != PluginTrust::Bundled,
                        current.manifest.id.as_str(),
                    )
                }
            };
            if replace {
                best = Some((plugin, pane));
            }
        }
        best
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

fn hydrate_bundled_executables(plugins: &mut [DiscoveredPlugin], current_exe: Option<&Path>) {
    let Some(exe_dir) = current_exe.and_then(Path::parent) else {
        return;
    };
    let deps_parent = (exe_dir.file_name() == Some(OsStr::new("deps")))
        .then(|| exe_dir.parent())
        .flatten();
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
            continue;
        }
        if let Some(parent_dir) = deps_parent
            && let Some(found) = resolve_entrypoint(parent_dir, &plugin.manifest.entrypoint)
        {
            plugin.executable = Some(found);
        }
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
        let registry = ExtensionRegistry::from_discovered(plugins);

        assert_eq!(registry.settings_entries().len(), 1);
        assert_eq!(registry.command_entries().len(), 1);

        assert!(registry.authorize_focus("corvid.agent-deck").is_ok());
        assert!(registry.authorize_surface("corvid.agent-deck").is_ok());

        // Minimal plugin lacks action.focus and ui.surface.
        assert!(registry.authorize_focus("community.minimal").is_err());
        assert!(registry.authorize_surface("community.minimal").is_err());
    }

    #[test]
    fn discover_workspace_plugins_orders_dependencies_and_entries() {
        let workspace_plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        if !workspace_plugins.is_dir() {
            return;
        }
        let registry = ExtensionRegistry::discover_in_dirs_for_scope(
            &[workspace_plugins],
            &[],
            None,
            PluginScope::Local,
        );
        assert!(
            registry
                .plugins()
                .iter()
                .any(|plugin| plugin.manifest.id == "corvid.agent-deck")
        );
        assert!(
            registry
                .settings_entries()
                .iter()
                .any(|entry| entry.plugin_id == "corvid.agent-deck" && entry.category == "Agents")
        );
        assert!(
            registry
                .command_entries()
                .iter()
                .any(|entry| entry.plugin_id == "corvid.agent-deck" && entry.title == "Agents")
        );

        let plan = registry.startup_order_for_scope(Some(PluginScope::Local));
        assert!(plan.blocked.is_empty());
        assert!(
            plan.ordered_plugin_ids
                .contains(&"corvid.ai-agents".to_owned())
        );
        assert!(
            plan.ordered_plugin_ids
                .contains(&"corvid.agent-deck".to_owned())
        );
        let ai_pos = plan
            .ordered_plugin_ids
            .iter()
            .position(|id| id == "corvid.ai-agents")
            .unwrap();
        let deck_pos = plan
            .ordered_plugin_ids
            .iter()
            .position(|id| id == "corvid.agent-deck")
            .unwrap();
        assert!(ai_pos < deck_pos);
        if registry
            .plugins()
            .iter()
            .any(|p| p.manifest.id == "corvid.code-reader")
        {
            assert!(
                plan.ordered_plugin_ids
                    .contains(&"corvid.code-reader".to_owned())
            );
            if let Some(guide_pos) = plan
                .ordered_plugin_ids
                .iter()
                .position(|id| id == "corvid.code-guide")
            {
                let reader_pos = plan
                    .ordered_plugin_ids
                    .iter()
                    .position(|id| id == "corvid.code-reader")
                    .unwrap();
                assert!(guide_pos < reader_pos);
            }
            let (viewer, pane) = registry
                .file_viewer_pane()
                .expect("corvid.code-reader should register file_viewer_pane");
            assert_eq!(viewer.manifest.id, "corvid.code-reader");
            assert_eq!(pane.view_kind, crate::FILE_VIEWER_VIEW_KIND);
            assert!(pane.handles_file_links);
        }
    }

    #[test]
    fn file_viewer_pane_prefers_bundled_and_checks_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let bundled_dir = dir.path().join("bundled");
        let user_dir = dir.path().join("user");
        let mk_plugin = |root: &Path, folder: &str, id: &str, trust: &str, perms: &str| {
            let pdir = root.join(folder);
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{id}",
                        "version": "0.1.0",
                        "publisher": "test",
                        "trust": "{trust}",
                        "kind": ["pane"],
                        "min_corvid_version": "0.15.0",
                        "entrypoint": {{ "unix": "bin" }},
                        "permissions": [{perms}],
                        "contributions": {{
                            "panes": [{{ "view_kind": "file_viewer", "title": "Viewer", "handles_file_links": true }}]
                        }}
                    }}"#
                ),
            )
            .unwrap();
        };
        mk_plugin(
            &user_dir,
            "user-viewer",
            "community.viewer",
            "user",
            r#""ui.pane", "read.workspace_files""#,
        );
        mk_plugin(
            &user_dir,
            "no-read",
            "community.no-read",
            "user",
            r#""ui.pane""#,
        );
        let reg_user = ExtensionRegistry::discover_in_dirs_for_scope(
            &[],
            std::slice::from_ref(&user_dir),
            None,
            PluginScope::Local,
        );
        assert_eq!(
            reg_user.file_viewer_pane().unwrap().0.manifest.id,
            "community.viewer"
        );

        mk_plugin(
            &bundled_dir,
            "bundled-viewer",
            "corvid.viewer",
            "bundled",
            r#""ui.pane", "read.workspace_files""#,
        );
        let reg_both = ExtensionRegistry::discover_in_dirs_for_scope(
            &[bundled_dir],
            &[user_dir],
            None,
            PluginScope::Local,
        );
        assert_eq!(
            reg_both.file_viewer_pane().unwrap().0.manifest.id,
            "corvid.viewer"
        );
    }

    #[test]
    fn authorize_action_respects_origin_and_disabled_state() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("command-only");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.command-only",
                "name": "Command Only",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "bin" },
                "permissions": ["read.terminals", "ui.commands"],
                "contributions": {
                    "commands": [
                        { "id": "refresh", "title": "Refresh", "action": "refresh" }
                    ]
                }
            }"#,
        )
        .unwrap();

        let plugins = discover_in_dirs(&[], &[dir.path().to_path_buf()]);
        let registry = ExtensionRegistry::from_discovered(plugins.clone());
        assert!(
            registry
                .authorize_action("community.command-only", ActionOrigin::Command)
                .is_ok()
        );
        assert!(
            registry
                .authorize_action("community.command-only", ActionOrigin::Surface)
                .is_err()
        );

        let disabled = ExtensionRegistry::from_discovered_with_disabled(
            plugins,
            BTreeSet::from(["community.command-only".to_owned()]),
        );
        assert!(!disabled.has_permission("community.command-only", PluginPermission::UiCommands));
        assert!(
            disabled
                .authorize_action("community.command-only", ActionOrigin::Command)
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
                        "permissions": ["read.terminals"]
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
        assert!(!ids.contains(&"corvid.agent-deck"));
        assert!(!ids.contains(&"community.local"));
        assert!(ids.contains(&"community.remote"));
        assert!(ids.contains(&"community.both"));
        assert!(remote_reg.is_enabled("community.remote"));
        assert!(!remote_reg.is_enabled("community.both"));
    }

    #[test]
    fn startup_order_resolves_dependencies_and_blocks_missing_or_cycles() {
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
                        { "id": "cmd-a", "title": "Cmd A" }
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
                        { "id": "cmd-b", "title": "Cmd B" }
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
        assert_eq!(reg.command_entries().len(), 2);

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
            crate::installer::enabled_dependents_from(
                reg.plugins().iter().map(|p| (
                    p.manifest.id.as_str(),
                    reg.is_enabled(&p.manifest.id),
                    &p.manifest.provides,
                    &p.manifest.requires,
                )),
                "corvid.b-provider",
            ),
            vec![(
                "corvid.a-consumer".to_owned(),
                vec!["ai.agents.v1".to_owned()]
            )]
        );
    }

    #[test]
    fn hydrate_bundled_executables_finds_packaged_sibling_and_macos_helper_executables() {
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
        std::fs::write(
            packaged_deck_dir.join("plugin.json"),
            sample_agent_deck_json(),
        )
        .unwrap();
        std::fs::write(
            packaged_ai_dir.join("plugin.json"),
            sample_agent_deck_json()
                .replace("corvid.agent-deck", "corvid.ai-agents")
                .replace("corvid-agent-deck", "corvid-ai-agents")
                .replace(r#""ui-surface", "#, ""),
        )
        .unwrap();
        let packaged_ai_bin = packaged_ai_dir.join(ai_bin_name);
        let packaged_deck_bin = packaged_deck_dir.join(deck_bin_name);
        std::fs::write(&packaged_ai_bin, b"bin").unwrap();
        std::fs::write(&packaged_deck_bin, b"bin").unwrap();

        let plugins = discover_in_dirs(&[dir.path().join("plugins")], &[]);
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == "corvid.ai-agents")
                .unwrap()
                .executable
                .as_deref(),
            Some(packaged_ai_bin.as_path())
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == "corvid.agent-deck")
                .unwrap()
                .executable
                .as_deref(),
            Some(packaged_deck_bin.as_path())
        );

        // 2. Fallback sibling layout: <exe_dir>/<bin> hydrated via hydrate_bundled_executables.
        std::fs::remove_file(&packaged_ai_bin).unwrap();
        std::fs::remove_file(&packaged_deck_bin).unwrap();
        let sibling_ai_bin = dir.path().join(ai_bin_name);
        let sibling_deck_bin = dir.path().join(deck_bin_name);
        std::fs::write(&sibling_ai_bin, b"bin").unwrap();
        std::fs::write(&sibling_deck_bin, b"bin").unwrap();
        let mut plugins = discover_in_dirs(&[dir.path().join("plugins")], &[]);
        hydrate_bundled_executables(&mut plugins, Some(&exe));
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == "corvid.ai-agents")
                .unwrap()
                .executable
                .as_deref(),
            Some(sibling_ai_bin.as_path())
        );
        assert_eq!(
            plugins
                .iter()
                .find(|p| p.manifest.id == "corvid.agent-deck")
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
        let deck_manifest = crate::manifest::PluginManifest::load_from_file(
            &packaged_deck_dir.join("plugin.json"),
            PluginTrust::Bundled,
        )
        .unwrap();
        assert_eq!(
            bundled_macos_helper_executable(&contents, &deck_manifest.entrypoint).as_deref(),
            Some(helper_bin.as_path())
        );
    }

    #[test]
    fn bundled_dir_precedence_protects_bundled_plugins_from_user_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("bundled/ai-agents");
        let user = dir.path().join("user/ai-agents");
        std::fs::create_dir_all(&bundled).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        let bundled_json = sample_agent_deck_json().replace("Agent Deck", "Bundled Deck");
        let user_json = sample_agent_deck_json().replace("Agent Deck", "Shadowed Deck");
        std::fs::write(bundled.join("plugin.json"), bundled_json).unwrap();
        std::fs::write(user.join("plugin.json"), user_json).unwrap();

        let registry = ExtensionRegistry::discover_in_dirs_for_scope(
            &[dir.path().join("bundled")],
            &[dir.path().join("user")],
            None,
            PluginScope::Local,
        );
        assert_eq!(registry.plugins().len(), 1);
        assert_eq!(registry.plugins()[0].manifest.name, "Bundled Deck");
        assert_eq!(registry.plugins()[0].manifest.trust, PluginTrust::Bundled);
    }
}
