use anyhow::{Context, Result};
use clap::Parser;
use corvid_code_guide::{CODE_GUIDE_PERMISSIONS, CODE_GUIDE_PLUGIN_ID, run_service};
use corvid_plugin_sdk::{HostClient, PluginEnv, watch_host_liveness};

#[derive(Parser)]
#[command(
    name = "corvid-code-guide",
    version,
    about = "Corvid Code Guide service"
)]
struct Options {}

fn main() -> Result<()> {
    let _ = Options::parse();
    let _ = watch_host_liveness(|| std::process::exit(0));
    let env = PluginEnv::from_env().context("reading plugin environment")?;
    let (client, events) = HostClient::connect(
        &env.extension_runtime_dir,
        CODE_GUIDE_PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        CODE_GUIDE_PERMISSIONS,
    )
    .context("connecting corvid-code-guide to ExtensionServer")?;
    run_service(client, events)
}
