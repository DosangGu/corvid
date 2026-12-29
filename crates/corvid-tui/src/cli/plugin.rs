use std::collections::BTreeSet;
use std::io::Read;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use corvid_extension_host::{
    AvailablePluginUpdate, CatalogPluginEntry, MAX_PLUGIN_ARCHIVE_BYTES, PluginInventoryRecord,
    PluginOrigin, PluginPermission, PluginStoreState, PreparedPluginPackage, check_plugin_update,
    current_plugin_target, default_plugin_dirs, download_and_verify_catalog_release,
    download_and_verify_release, effective_registry_url, enabled_dependents_of, fetch_registry,
    install_verified_archive_with_metadata, list_installed_plugins, primary_user_plugins_dir,
    resolve_catalog_dependencies, uninstall_plugin, validate_registry_url, validate_sha256_hex,
};
use corvid_protocol::valid_plugin_id;

#[derive(Args)]
pub struct Options {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List installed plugins (bundled and user).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Download, verify SHA-256, and install a plugin from a registry or GitHub Releases.
    Install {
        /// Plugin ID (from a configured registry), GitHub repository (owner/repo), or GitHub URL.
        #[arg(required_unless_present = "recommended")]
        target: Option<String>,
        /// Install all recommended first-party plugins from the official registry.
        #[arg(long, conflicts_with = "target")]
        recommended: bool,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Update one or all installed plugins from their recorded install sources.
    Update {
        #[arg(required_unless_present = "all")]
        plugin_id: Option<String>,
        #[arg(long, conflicts_with = "plugin_id")]
        all: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Manage configured plugin registry URLs.
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
    },
    /// Install a SHA-256 verified plugin archive read from stdin.
    #[command(hide = true)]
    InstallStdin {
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Uninstall a user-installed plugin.
    Remove {
        plugin_id: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Enable a user-installed plugin.
    Enable {
        plugin_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Disable a user-installed plugin.
    Disable {
        plugin_id: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum RegistryCommand {
    /// List configured plugin registries (official default + custom).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a custom HTTPS plugin registry URL.
    Add { url: String },
    /// Remove a custom plugin registry URL.
    Remove { url: String },
}

pub fn run(options: Options) -> Result<u32> {
    match options.command {
        Command::List { json } => {
            let records = list_plugins()?;
            if json {
                println!("{}", serde_json::to_string(&records)?);
            } else {
                print_records(&records);
            }
            Ok(0)
        }
        Command::Install {
            target,
            recommended,
            version,
            yes,
            json,
        } => run_install(target, recommended, version, yes, json),
        Command::Update {
            plugin_id,
            all,
            yes,
            json,
        } => run_update(plugin_id, all, yes, json),
        Command::Registry { command } => run_registry(command),
        Command::InstallStdin { sha256, id, json } => {
            validate_sha256_hex(&sha256.to_ascii_lowercase())?;
            if let Some(plugin_id) = id.as_deref() {
                ensure!(
                    valid_plugin_id(plugin_id),
                    "invalid plugin id '{plugin_id}'"
                );
            }
            let mut archive_bytes = Vec::new();
            let mut limited = std::io::stdin()
                .lock()
                .take((MAX_PLUGIN_ARCHIVE_BYTES + 1) as u64);
            limited
                .read_to_end(&mut archive_bytes)
                .context("reading plugin archive from stdin")?;
            ensure!(
                archive_bytes.len() <= MAX_PLUGIN_ARCHIVE_BYTES,
                "plugin archive exceeds {} bytes",
                MAX_PLUGIN_ARCHIVE_BYTES
            );
            let exe = std::env::current_exe().ok();
            let (bundled, _) = default_plugin_dirs(exe.as_deref());
            let user_dir = primary_user_plugins_dir()?;
            let record = install_verified_archive_with_metadata(
                &archive_bytes,
                &sha256,
                &bundled,
                &user_dir,
                id.as_deref(),
                None,
            )?;
            if json {
                println!("{}", serde_json::to_string(&record)?);
            } else {
                println!("Installed {} v{}", record.id, record.version);
            }
            Ok(0)
        }
        Command::Remove {
            plugin_id,
            force,
            json,
        } => {
            if !force {
                ensure_no_enabled_dependents(&plugin_id, "remove")?;
            }
            let exe = std::env::current_exe().ok();
            let (bundled, _) = default_plugin_dirs(exe.as_deref());
            let user_dir = primary_user_plugins_dir()?;
            let removed = uninstall_plugin(&bundled, &user_dir, &plugin_id)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "id": plugin_id, "removed": removed })
                );
            } else if removed {
                println!("Removed plugin {plugin_id}");
            } else {
                println!("Plugin {plugin_id} was not installed");
            }
            Ok(0)
        }
        Command::Enable { plugin_id, json } => set_enabled(&plugin_id, true, false, json),
        Command::Disable {
            plugin_id,
            force,
            json,
        } => set_enabled(&plugin_id, false, force, json),
    }
}

fn list_plugins() -> Result<Vec<PluginInventoryRecord>> {
    let exe = std::env::current_exe().ok();
    let (bundled, _) = default_plugin_dirs(exe.as_deref());
    let user_dir = primary_user_plugins_dir()?;
    list_installed_plugins(&bundled, &user_dir)
}

fn ensure_no_enabled_dependents_in(
    records: &[PluginInventoryRecord],
    plugin_id: &str,
    action: &str,
) -> Result<()> {
    let dependents = enabled_dependents_of(records, plugin_id);
    if dependents.is_empty() {
        return Ok(());
    }
    let summary: Vec<String> = dependents
        .into_iter()
        .map(|(dep_id, svcs)| format!("{dep_id} (requires {})", svcs.join(", ")))
        .collect();
    bail!(
        "cannot {action} '{plugin_id}' while enabled dependents rely on it: {}; pass --force to override",
        summary.join("; ")
    )
}

fn ensure_no_enabled_dependents(plugin_id: &str, action: &str) -> Result<()> {
    let records = list_plugins()?;
    ensure_no_enabled_dependents_in(&records, plugin_id, action)
}

fn set_enabled(plugin_id: &str, enabled: bool, force: bool, json: bool) -> Result<u32> {
    ensure!(
        valid_plugin_id(plugin_id),
        "invalid plugin id '{plugin_id}'"
    );
    if !enabled && !force {
        ensure_no_enabled_dependents(plugin_id, "disable")?;
    }
    let user_dir = primary_user_plugins_dir()?;
    let mut state = PluginStoreState::load(&user_dir)?;
    state.set_enabled(plugin_id, enabled);
    state.save(&user_dir)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "id": plugin_id, "enabled": enabled })
        );
    } else {
        println!(
            "Plugin {plugin_id} {}",
            if enabled { "enabled" } else { "disabled" }
        );
    }
    Ok(0)
}

fn print_records(records: &[PluginInventoryRecord]) {
    if records.is_empty() {
        println!("No plugins installed.");
        return;
    }
    for record in records {
        let status = if record.enabled {
            "enabled"
        } else {
            "disabled"
        };
        println!(
            "{}\t{}\t{}\t{}",
            record.id, record.version, status, record.name
        );
    }
}

fn confirm_prompt(prompt: &str) -> Result<bool> {
    eprint!("{prompt}");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn confirm_package_install(prepared: &PreparedPluginPackage) -> Result<()> {
    eprintln!(
        "Plugin '{}' ({}) v{} [{}]",
        prepared.manifest.name,
        prepared.manifest.id,
        prepared.manifest.version,
        prepared.origin.label(),
    );
    eprintln!("Source: {} ({})", prepared.repo, prepared.tag_name);
    eprintln!("SHA-256: {}", prepared.sha256);
    let perms: Vec<&str> = prepared
        .manifest
        .permissions
        .iter()
        .map(|p| p.as_str())
        .collect();
    eprintln!(
        "Permissions: {}",
        if perms.is_empty() {
            "none".to_owned()
        } else {
            perms.join(", ")
        }
    );
    if prepared.origin == PluginOrigin::External {
        eprintln!(
            "Notice: Third-party plugins are not audited or warranted by Corvid. Install only from sources you trust."
        );
    }
    if !confirm_prompt("Install this plugin? [y/N]: ")? {
        bail!("plugin installation cancelled");
    }
    Ok(())
}

fn configured_registries(state: &PluginStoreState) -> Vec<String> {
    let mut urls = vec![effective_registry_url(None)];
    for custom in state.registries() {
        if !urls.contains(custom) {
            urls.push(custom.clone());
        }
    }
    urls
}

fn install_prepared_package(
    prepared: &PreparedPluginPackage,
    bundled: &[std::path::PathBuf],
    user_dir: &std::path::Path,
) -> Result<PluginInventoryRecord> {
    install_verified_archive_with_metadata(
        &prepared.archive_bytes,
        &prepared.sha256,
        bundled,
        user_dir,
        Some(&prepared.manifest.id),
        Some(prepared.source.clone()),
    )
}

fn find_catalog_entry<'a>(
    registries: &'a [(String, corvid_extension_host::RegistryIndex)],
    plugin_id: &str,
) -> Option<(&'a str, &'a CatalogPluginEntry)> {
    for (url, index) in registries {
        if let Some(entry) = index.plugins.iter().find(|p| p.id == plugin_id) {
            return Some((url.as_str(), entry));
        }
    }
    None
}

fn run_install(
    target: Option<String>,
    recommended: bool,
    version: Option<String>,
    yes: bool,
    json: bool,
) -> Result<u32> {
    let target_triple = current_plugin_target()?;
    let exe = std::env::current_exe().ok();
    let (bundled, _) = default_plugin_dirs(exe.as_deref());
    let user_dir = primary_user_plugins_dir()?;
    let state = PluginStoreState::load(&user_dir)?;
    let existing = list_installed_plugins(&bundled, &user_dir)?;
    let installed_provides: BTreeSet<String> = existing
        .iter()
        .filter(|p| p.enabled)
        .flat_map(|p| p.provides.iter().cloned())
        .collect();

    if recommended {
        let reg_url = effective_registry_url(None);
        let index = fetch_registry(Some(&reg_url))?;
        let mut plan_ids = Vec::new();
        for entry in index.plugins.iter().filter(|e| e.recommended) {
            for dep in resolve_catalog_dependencies(&index, &entry.id, &installed_provides) {
                if !plan_ids.contains(&dep.id) {
                    plan_ids.push(dep.id.clone());
                }
            }
        }
        ensure!(
            !plan_ids.is_empty(),
            "official registry at {reg_url} lists no recommended plugins yet"
        );
        let mut installed_records = Vec::new();
        for id in plan_ids {
            let entry = index
                .plugins
                .iter()
                .find(|e| e.id == id)
                .context("missing recommended entry")?;
            let prepared = download_and_verify_catalog_release(
                &reg_url,
                entry,
                env!("CARGO_PKG_VERSION"),
                target_triple,
            )?;
            if !yes {
                confirm_package_install(&prepared)?;
            }
            installed_records.push(install_prepared_package(&prepared, &bundled, &user_dir)?);
        }
        if json {
            println!("{}", serde_json::to_string(&installed_records)?);
        } else {
            for record in &installed_records {
                println!(
                    "Installed {} ({}) v{}",
                    record.name, record.id, record.version
                );
            }
        }
        return Ok(0);
    }

    let raw_target = target.context("specify a plugin ID, GitHub repo, or --recommended")?;
    let looks_like_plugin_id = valid_plugin_id(&raw_target) && !raw_target.contains('/');
    if looks_like_plugin_id && version.is_none() {
        let mut loaded = Vec::new();
        for url in configured_registries(&state) {
            if let Ok(index) = fetch_registry(Some(&url)) {
                loaded.push((url, index));
            }
        }
        if let Some((reg_url, _)) = find_catalog_entry(&loaded, &raw_target) {
            let reg_url = reg_url.to_owned();
            let index = &loaded
                .iter()
                .find(|(u, _)| u == &reg_url)
                .expect("just found")
                .1;
            let entries = resolve_catalog_dependencies(index, &raw_target, &installed_provides);
            let mut installed_records = Vec::new();
            for entry in entries {
                let prepared = download_and_verify_catalog_release(
                    &reg_url,
                    entry,
                    env!("CARGO_PKG_VERSION"),
                    target_triple,
                )?;
                if !yes {
                    confirm_package_install(&prepared)?;
                }
                installed_records.push(install_prepared_package(&prepared, &bundled, &user_dir)?);
            }
            if json {
                if installed_records.len() == 1 {
                    println!("{}", serde_json::to_string(&installed_records[0])?);
                } else {
                    println!("{}", serde_json::to_string(&installed_records)?);
                }
            } else {
                for record in &installed_records {
                    println!(
                        "Installed {} ({}) v{}",
                        record.name, record.id, record.version
                    );
                }
            }
            return Ok(0);
        }
    }

    let prepared = download_and_verify_release(&raw_target, version.as_deref(), target_triple)?;
    if !yes {
        confirm_package_install(&prepared)?;
    }
    let record = install_prepared_package(&prepared, &bundled, &user_dir)?;
    if json {
        println!("{}", serde_json::to_string(&record)?);
    } else {
        println!(
            "Installed {} ({}) v{}",
            record.name, record.id, record.version
        );
    }
    Ok(0)
}

fn confirm_update_escalation(
    update: &AvailablePluginUpdate,
    added_perms: &BTreeSet<PluginPermission>,
) -> Result<()> {
    if added_perms.is_empty() {
        return Ok(());
    }
    let added: Vec<&str> = added_perms.iter().map(|p| p.as_str()).collect();
    eprintln!(
        "Plugin '{}' ({} -> {}) requests new permissions: {}",
        update.plugin_id,
        update.current_version,
        update.next_version,
        added.join(", "),
    );
    if !confirm_prompt("Approve new permissions and update? [y/N]: ")? {
        bail!("plugin update cancelled");
    }
    Ok(())
}

fn run_update(plugin_id: Option<String>, all: bool, yes: bool, json: bool) -> Result<u32> {
    let target_triple = current_plugin_target()?;
    let exe = std::env::current_exe().ok();
    let (bundled, _) = default_plugin_dirs(exe.as_deref());
    let user_dir = primary_user_plugins_dir()?;
    let state = PluginStoreState::load(&user_dir)?;
    let installed = list_installed_plugins(&bundled, &user_dir)?;

    let targets: Vec<&PluginInventoryRecord> = if all {
        installed.iter().collect()
    } else {
        let id = plugin_id.context("specify a plugin ID or --all")?;
        ensure!(valid_plugin_id(&id), "invalid plugin id '{id}'");
        let rec = installed
            .iter()
            .find(|r| r.id == id)
            .with_context(|| format!("plugin '{id}' is not installed"))?;
        vec![rec]
    };

    let mut updated = Vec::new();
    for rec in targets {
        let Some(source) = state.source(&rec.id) else {
            if !all {
                bail!(
                    "plugin '{}' has no recorded install source; reinstall from a registry or GitHub repo",
                    rec.id
                );
            }
            continue;
        };
        let Some(update) = check_plugin_update(
            &rec.id,
            &rec.version,
            source,
            env!("CARGO_PKG_VERSION"),
            target_triple,
        )?
        else {
            continue;
        };
        let added = state.newly_added_permissions(&rec.id, &update.prepared.manifest.permissions);
        if !yes {
            confirm_update_escalation(&update, &added)?;
        }
        let record = install_prepared_package(&update.prepared, &bundled, &user_dir)?;
        updated.push(record);
    }

    if json {
        println!("{}", serde_json::to_string(&updated)?);
    } else if updated.is_empty() {
        println!("All checked plugins are up to date.");
    } else {
        for record in &updated {
            println!(
                "Updated {} ({}) to v{}",
                record.name, record.id, record.version
            );
        }
    }
    Ok(0)
}

fn run_registry(command: RegistryCommand) -> Result<u32> {
    let user_dir = primary_user_plugins_dir()?;
    let mut state = PluginStoreState::load(&user_dir)?;
    match command {
        RegistryCommand::List { json } => {
            let urls = configured_registries(&state);
            if json {
                println!("{}", serde_json::to_string(&urls)?);
            } else {
                for url in urls {
                    println!("{url}");
                }
            }
        }
        RegistryCommand::Add { url } => {
            let trimmed = url.trim().to_owned();
            validate_registry_url(&trimmed)?;
            if state.add_registry(trimmed.clone()) {
                state.save(&user_dir)?;
                println!("Added registry {trimmed}");
            } else {
                println!("Registry already configured: {trimmed}");
            }
        }
        RegistryCommand::Remove { url } => {
            let trimmed = url.trim();
            if state.remove_registry(trimmed) {
                state.save(&user_dir)?;
                println!("Removed registry {trimmed}");
            } else {
                println!("Registry was not configured: {trimmed}");
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use corvid_extension_host::{PluginScope, install_verified_archive, sha256_hex};

    use super::*;

    #[test]
    fn install_remove_and_toggle_state_in_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = r#"{
            "schema_version": 1,
            "id": "community.cli-test",
            "name": "CLI Test",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local", "remote"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "cli-bin", "windows": "cli-bin.exe" },
            "permissions": ["read.hosts"]
        }"#;
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(Cursor::new(&mut tar_buf));
            for (name, data) in [
                ("plugin.json", manifest.as_bytes()),
                ("cli-bin", b"#!/bin/sh\n"),
                ("cli-bin.exe", b"MZ"),
            ] {
                let mut hdr = tar::Header::new_ustar();
                hdr.set_entry_type(tar::EntryType::Regular);
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o644);
                builder.append_data(&mut hdr, name, data).unwrap();
            }
            builder.finish().unwrap();
        }
        let sha = sha256_hex(&tar_buf);
        let record =
            install_verified_archive(&tar_buf, &sha, &[], dir.path(), Some("community.cli-test"))
                .unwrap();
        assert!(record.scope.contains(&PluginScope::Remote));

        let mut state = PluginStoreState::load(dir.path()).unwrap();
        state.set_enabled("community.cli-test", false);
        state.save(dir.path()).unwrap();
        let listed = list_installed_plugins(&[], dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].enabled);

        assert!(uninstall_plugin(&[], dir.path(), "community.cli-test").unwrap());
    }

    #[test]
    fn dependent_guardrail_blocks_without_force_and_allows_after_disabling_dependent() {
        let dir = tempfile::tempdir().unwrap();
        let make_tar = |manifest: &str| {
            let mut tar_buf = Vec::new();
            {
                let mut builder = tar::Builder::new(Cursor::new(&mut tar_buf));
                for (name, data) in [
                    ("plugin.json", manifest.as_bytes()),
                    ("bin", b"#!/bin/sh\n"),
                    ("bin.exe", b"MZ"),
                ] {
                    let mut hdr = tar::Header::new_ustar();
                    hdr.set_entry_type(tar::EntryType::Regular);
                    hdr.set_size(data.len() as u64);
                    hdr.set_mode(0o644);
                    builder.append_data(&mut hdr, name, data).unwrap();
                }
                builder.finish().unwrap();
            }
            tar_buf
        };

        let prov_tar = make_tar(
            r#"{
                "schema_version": 1,
                "id": "corvid.ai-agents",
                "name": "AI Agents",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin", "windows": "bin.exe" },
                "provides": ["ai.agents.v1"],
                "permissions": ["service.provide"]
            }"#,
        );
        let cons_tar = make_tar(
            r#"{
                "schema_version": 1,
                "id": "corvid.consumer",
                "name": "Consumer",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin", "windows": "bin.exe" },
                "requires": ["ai.agents.v1"],
                "permissions": ["service.consume"]
            }"#,
        );

        install_verified_archive(&prov_tar, &sha256_hex(&prov_tar), &[], dir.path(), None).unwrap();
        install_verified_archive(&cons_tar, &sha256_hex(&cons_tar), &[], dir.path(), None).unwrap();

        let listed = list_installed_plugins(&[], dir.path()).unwrap();
        let err = ensure_no_enabled_dependents_in(&listed, "corvid.ai-agents", "disable")
            .unwrap_err()
            .to_string();
        assert!(err.contains("corvid.consumer"));
        assert!(err.contains("--force"));

        let mut state = PluginStoreState::load(dir.path()).unwrap();
        state.set_enabled("corvid.consumer", false);
        state.save(dir.path()).unwrap();
        let listed_after = list_installed_plugins(&[], dir.path()).unwrap();
        assert!(
            ensure_no_enabled_dependents_in(&listed_after, "corvid.ai-agents", "disable").is_ok()
        );
    }
}
