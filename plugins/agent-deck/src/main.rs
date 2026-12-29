#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod platform;
mod runtime;
mod shell;
mod ui;

use app::signal as ui_signal;
use runtime::{ai_agents_client, background, catalog};

use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "corvid-agent-deck",
    version,
    about = "Corvid Agent Deck Desktop plugin"
)]
struct Options {
    /// Start without taking focus; tray mode stays hidden when its backend works.
    #[arg(long)]
    background: bool,
    /// ExtensionHost runtime directory for ai.agents.v1 Service Bus mode.
    #[arg(long, hide = true)]
    extension_runtime_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    let ext_dir = options
        .extension_runtime_dir
        .or_else(|| std::env::var_os("CORVID_EXTENSION_RUNTIME_DIR").map(PathBuf::from))
        .filter(|path| !path.as_os_str().is_empty())
        .context("Agent Deck runs as a Corvid Desktop plugin. Open Agents from Corvid Desktop.")?;

    let data_dir = match std::env::var_os("CORVID_PLUGIN_DATA_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => default_plugin_data_dir()?,
    };
    std::fs::create_dir_all(&data_dir)?;

    #[cfg(windows)]
    if let Err(err) = platform::identify() {
        eprintln!("corvid-agent-deck: could not register AppUserModelId: {err:#}");
    }
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        gpui::GraphicalEnvironment::detect()
            .x11_display
            .is_some_and(|display| !display.is_empty()),
        "Agent Deck requires an X11 or XWayland display"
    );

    let signal = ui_signal::UiSignal::default();
    let liveness_signal = signal.clone();
    corvid_plugin_sdk::watch_host_liveness(move || {
        liveness_signal.quit();
        std::thread::sleep(std::time::Duration::from_secs(3));
        std::process::exit(0);
    });
    let (ai_agents, snapshots) =
        ai_agents_client::AiAgentsBridge::connect_sdk(ext_dir, signal.clone());
    let preferences = shell::Window::load(&data_dir, options.background)?;
    let (updates, update_rx) = corvid_async::mpsc::channel(16);
    let background = background::Background::start(update_rx, signal.clone(), platform::start)?;
    let catalog = catalog::Catalog::start(ai_agents.clone(), snapshots, signal.clone(), updates)?;
    app::run(
        app::Session {
            state_dir: data_dir,
            background,
            signal,
            catalog,
            ai_agents,
        },
        preferences,
    );
    Ok(())
}

fn default_plugin_data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .context("LOCALAPPDATA is not set")?;
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("Library/Application Support/Corvid"))
        .context("HOME is not set")?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .context("XDG_DATA_HOME and HOME are not set")?
        .join("corvid");

    #[cfg(windows)]
    let base = base.join("corvid");

    Ok(base.join("plugin-data").join("corvid.agent-deck"))
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::Options;

    #[test]
    fn version_and_sdk_options_parse() {
        let rendered = Options::command().render_version();
        assert_eq!(
            rendered.trim(),
            format!("corvid-agent-deck {}", env!("CARGO_PKG_VERSION"))
        );

        let base = Options::parse_from(["corvid-agent-deck"]);
        assert!(!base.background);
        assert!(base.extension_runtime_dir.is_none());

        let hosted = Options::parse_from([
            "corvid-agent-deck",
            "--background",
            "--extension-runtime-dir",
            "/tmp/ext",
        ]);
        assert!(hosted.background);
        assert_eq!(
            hosted.extension_runtime_dir.as_deref(),
            Some(std::path::Path::new("/tmp/ext"))
        );
    }
}
