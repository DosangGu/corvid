use std::io::Read;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use corvid_extension_host::{
    MAX_PLUGIN_ARCHIVE_BYTES, PluginInventoryRecord, PluginStoreState, current_plugin_target,
    default_plugin_dirs, download_and_verify_release, enabled_dependents_of,
    install_verified_archive, list_installed_plugins, primary_user_plugins_dir, uninstall_plugin,
    validate_sha256_hex,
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
    /// Download, verify SHA-256, and install a plugin from GitHub Releases.
    Install {
        /// First-party GitHub repository (DosangGu/<repo> or GitHub URL).
        repo: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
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
            repo,
            version,
            yes,
            json,
        } => {
            let target = current_plugin_target()?;
            let prepared = download_and_verify_release(&repo, version.as_deref(), target)?;
            if !yes {
                eprintln!(
                    "Plugin '{}' ({}) v{} from {}",
                    prepared.manifest.name,
                    prepared.manifest.id,
                    prepared.manifest.version,
                    prepared.repo
                );
                eprintln!("SHA-256: {}", prepared.sha256);
                let perms: Vec<&str> = prepared
                    .manifest
                    .permissions
                    .iter()
                    .map(|p| p.as_str())
                    .collect();
                eprintln!("Permissions: {}", perms.join(", "));
                eprint!("Install this plugin? [y/N]: ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    bail!("plugin installation cancelled");
                }
            }
            let exe = std::env::current_exe().ok();
            let (bundled, _) = default_plugin_dirs(exe.as_deref());
            let user_dir = primary_user_plugins_dir()?;
            let record = install_verified_archive(
                &prepared.archive_bytes,
                &prepared.sha256,
                &bundled,
                &user_dir,
                Some(&prepared.manifest.id),
            )?;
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
            let record = install_verified_archive(
                &archive_bytes,
                &sha256,
                &bundled,
                &user_dir,
                id.as_deref(),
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use corvid_extension_host::{PluginScope, sha256_hex};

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
