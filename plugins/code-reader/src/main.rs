use anyhow::{Context, Result};
use clap::Parser;
use corvid_code_reader::syntax::GrammarPackRegistry;
use corvid_code_reader::{CODE_READER_PERMISSIONS, CODE_READER_PLUGIN_ID, CodeReaderApp};
use corvid_plugin_sdk::{HostClient, PluginEnv, watch_host_liveness};

#[derive(Parser)]
#[command(
    name = "corvid-code-reader",
    version,
    about = "Corvid Code Reader plugin"
)]
struct Options {}

fn main() -> Result<()> {
    let _ = Options::parse();
    let _ = watch_host_liveness(|| std::process::exit(0));
    let env = PluginEnv::from_env().context("reading plugin environment")?;
    let grammars = GrammarPackRegistry::load_from_default_dirs();
    let (client, events) = HostClient::connect(
        &env.extension_runtime_dir,
        CODE_READER_PLUGIN_ID,
        env!("CARGO_PKG_VERSION"),
        CODE_READER_PERMISSIONS,
    )
    .context("connecting corvid-code-reader to ExtensionServer")?;
    let mut app = CodeReaderApp::new(client, events, grammars);
    app.run()
}
