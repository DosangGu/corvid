use std::io::Read;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use corvid_extension_host::{
    MAX_PLUGIN_ARCHIVE_BYTES, PluginStoreState, default_plugin_dirs, install_verified_archive,
    list_installed_plugins, primary_user_plugins_dir, uninstall_plugin, validate_sha256_hex,
};
use corvid_protocol::valid_plugin_id;

#[derive(Args)]
pub struct Options {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    List {
        #[arg(long)]
        json: bool,
    },
    InstallStdin {
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Remove {
        plugin_id: String,
        #[arg(long)]
        json: bool,
    },
    Enable {
        plugin_id: String,
        #[arg(long)]
        json: bool,
    },
    Disable {
        plugin_id: String,
        #[arg(long)]
        json: bool,
    },
}

pub fn run(options: Options) -> Result<()> {
    match options.command {
        Command::List { json } => {
            let exe = std::env::current_exe().ok();
            let (bundled, _) = default_plugin_dirs(exe.as_deref());
            let user_dir = primary_user_plugins_dir()?;
            let records = list_installed_plugins(&bundled, &user_dir)?;
            if json {
                println!("{}", serde_json::to_string(&records)?);
            } else {
                for record in records {
                    println!("{}\t{}", record.id, record.version);
                }
            }
            Ok(())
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
            Ok(())
        }
        Command::Remove { plugin_id, json } => {
            let exe = std::env::current_exe().ok();
            let (bundled, _) = default_plugin_dirs(exe.as_deref());
            let user_dir = primary_user_plugins_dir()?;
            let removed = uninstall_plugin(&bundled, &user_dir, &plugin_id)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "id": plugin_id, "removed": removed })
                );
            }
            Ok(())
        }
        Command::Enable { plugin_id, json } => set_enabled(&plugin_id, true, json),
        Command::Disable { plugin_id, json } => set_enabled(&plugin_id, false, json),
    }
}

fn set_enabled(plugin_id: &str, enabled: bool, json: bool) -> Result<()> {
    ensure!(
        valid_plugin_id(plugin_id),
        "invalid plugin id '{plugin_id}'"
    );
    let user_dir = primary_user_plugins_dir()?;
    let mut state = PluginStoreState::load(&user_dir)?;
    state.set_enabled(plugin_id, enabled);
    state.save(&user_dir)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "id": plugin_id, "enabled": enabled })
        );
    }
    Ok(())
}
