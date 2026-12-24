#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use corvid_ai_agents::{REQUIRED_PERMISSIONS, run_with_client};
use corvid_plugin_sdk::{HostClient, PluginEnv};

#[derive(Parser)]
#[command(name = "corvid-ai-agents", version)]
struct Cli {
    /// Override the extension runtime directory (defaults to CORVID_EXTENSION_RUNTIME_DIR).
    #[arg(long)]
    extension_runtime_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    corvid_plugin_sdk::watch_host_liveness(|| {
        std::process::exit(0);
    });
    let env = PluginEnv::from_env().ok();
    let (client, events) = match cli.extension_runtime_dir {
        Some(dir) => {
            let plugin_id = env
                .as_ref()
                .map_or("corvid.ai-agents", |e| e.plugin_id.as_str());
            let version = env
                .as_ref()
                .map_or(env!("CARGO_PKG_VERSION"), |e| e.plugin_version.as_str());
            HostClient::connect(&dir, plugin_id, version, REQUIRED_PERMISSIONS)?
        }
        None => HostClient::connect_from_env(REQUIRED_PERMISSIONS)?,
    };
    run_with_client(client, events, None)
}
