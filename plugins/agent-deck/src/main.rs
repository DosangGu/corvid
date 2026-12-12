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
use corvid_companion::monitor::{self, Scope};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "corvid-agent-deck",
    version,
    about = "Corvid Agent Deck agent status display"
)]
struct Options {
    /// Existing companion configuration; Desktop supplies its verified host scope.
    #[arg(long)]
    state_dir: Option<PathBuf>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    #[arg(long, hide = true, conflicts_with = "socket_dir")]
    socket_name: Option<String>,
    #[cfg(windows)]
    #[arg(long)]
    pipe_instance: Option<String>,
    /// Start without taking focus; tray mode stays hidden when its backend works.
    #[arg(long)]
    background: bool,
    #[arg(long, hide = true)]
    companion_service: bool,
    #[arg(long, hide = true)]
    managed_start: bool,
    /// Refresh a running instance in its existing scope, preserving visibility.
    #[arg(long, hide = true)]
    refresh_running: bool,
    /// Optional ExtensionHost runtime directory for ai.agents.v1 Service Bus mode.
    #[arg(long, hide = true)]
    extension_runtime_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    let extension_runtime_dir = options
        .extension_runtime_dir
        .clone()
        .or_else(|| std::env::var_os("CORVID_EXTENSION_RUNTIME_DIR").map(PathBuf::from));
    if let Some(ext_dir) = extension_runtime_dir
        .clone()
        .filter(|_| is_sdk_hosted_mode(&options, extension_runtime_dir.as_deref()))
    {
        return run_sdk_hosted(ext_dir, options.background);
    }
    let extension_auth_token = std::env::var("CORVID_PLUGIN_AUTH_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    let root = corvid_protocol::paths::state_directory(
        corvid_protocol::paths::StateRole::AgentDeck,
        options.state_dir.clone(),
    )?;
    let state_dir = root.clone();
    let mut scope = monitor::discover(&root)?
        .into_iter()
        .next()
        .context("No monitored hosts yet. Connect a host in Corvid Desktop or TUI first.")?;
    #[cfg(windows)]
    if let Some(address) = options.pipe_instance {
        scope.address = address;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(address) = options.socket_dir {
        scope.address = address;
    }
    #[cfg(target_os = "macos")]
    if let Some(name) = options.socket_name {
        scope.address = corvid_protocol::paths::macos_named_socket(name.as_ref())?.prepare()?;
    }
    let runtime = compio::runtime::Runtime::new()?;
    if options.companion_service {
        return runtime.block_on(corvid_companion::run(
            &scope.address,
            &scope.state,
            std::future::pending(),
        ));
    }
    #[cfg(not(windows))]
    if options.refresh_running {
        let profile = corvid_agent_deck_ui::standalone::scope::profile_root(
            &scope.state,
            scope.config.host_id,
        )
        .to_owned();
        return runtime.block_on(
            corvid_agent_deck_ui::standalone::unix_lifecycle::refresh_profile(
                &std::env::current_exe()?,
                &profile,
                Some(scope),
                extension_runtime_dir.as_deref(),
                extension_auth_token.as_deref(),
            ),
        );
    }
    if !options.managed_start {
        scope = runtime.block_on(corvid_agent_deck_ui::standalone::scope::shared_scope(scope))?;
    }
    let Scope {
        state,
        address,
        config,
    } = scope;
    #[cfg(windows)]
    if options.refresh_running {
        use corvid_agent_deck_ui::standalone::lifecycle::ensure_current;
        runtime.block_on(ensure_current(
            &std::env::current_exe()?,
            &state,
            &address,
            &config,
            false,
            extension_runtime_dir.as_deref(),
            extension_auth_token.as_deref(),
        ))?;
        return Ok(());
    }
    #[cfg(windows)]
    if !options.managed_start
        && let Some(mut client) =
            runtime.block_on(corvid_agent_deck_ui::standalone::lifecycle::ensure_current(
                &std::env::current_exe()?,
                &state,
                &address,
                &config,
                false,
                extension_runtime_dir.as_deref(),
                extension_auth_token.as_deref(),
            ))?
    {
        if !options.background {
            runtime.block_on(client.activate(false))?;
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    if !options.managed_start
        && let Some(mut client) = runtime.block_on(
            corvid_agent_deck_ui::standalone::unix_lifecycle::ensure_current(
                &std::env::current_exe()?,
                &state,
                &address,
                &config,
                false,
                extension_runtime_dir.as_deref(),
                extension_auth_token.as_deref(),
            ),
        )?
    {
        if !options.background {
            runtime.block_on(client.activate(false))?;
        }
        return Ok(());
    }
    drop(runtime);
    #[cfg(windows)]
    platform::identify(config.controller_id)?;
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        gpui::GraphicalEnvironment::detect()
            .x11_display
            .is_some_and(|display| !display.is_empty()),
        "Agent Deck requires an X11 or XWayland display"
    );
    let host_id = config.host_id;
    let signal = ui_signal::UiSignal::default();
    let ai_agents =
        ai_agents_client::AiAgentsBridge::connect_background(extension_runtime_dir, signal.clone());
    let preferences = shell::Window::load(&state, options.background)?;
    let (updates, update_rx) = corvid_async::mpsc::channel(16);
    let background = background::Background::start(
        state.clone(),
        address.clone(),
        config,
        update_rx,
        signal.clone(),
        ai_agents.clone(),
        platform::start,
    )?;
    let catalog = catalog::Catalog::start(
        state,
        host_id,
        address,
        signal.clone(),
        background.desktop.clone(),
        updates,
    )?;
    app::run(
        app::Session {
            state_dir,
            background,
            signal,
            catalog,
            ai_agents,
        },
        preferences,
    );
    Ok(())
}

impl Options {
    fn has_standalone_override(&self) -> bool {
        let platform_override = {
            #[cfg(target_os = "linux")]
            {
                self.socket_dir.is_some()
            }
            #[cfg(target_os = "macos")]
            {
                self.socket_dir.is_some() || self.socket_name.is_some()
            }
            #[cfg(windows)]
            {
                self.pipe_instance.is_some()
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            {
                false
            }
        };
        self.state_dir.is_some()
            || self.managed_start
            || self.companion_service
            || self.refresh_running
            || platform_override
    }
}

fn is_sdk_hosted_mode(options: &Options, extension_runtime_dir: Option<&std::path::Path>) -> bool {
    extension_runtime_dir.is_some() && !options.has_standalone_override()
}

fn run_sdk_hosted(ext_dir: PathBuf, background_start: bool) -> Result<()> {
    let data_dir = match std::env::var_os("CORVID_PLUGIN_DATA_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => corvid_protocol::paths::state_directory(
            corvid_protocol::paths::StateRole::AgentDeck,
            None,
        )?,
    };
    std::fs::create_dir_all(&data_dir)?;
    #[cfg(windows)]
    if let Err(err) = platform::identify(uuid::Uuid::new_v4()) {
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
    let (ai_agents, snapshots) =
        ai_agents_client::AiAgentsBridge::connect_sdk(ext_dir, signal.clone());
    let preferences = shell::Window::load(&data_dir, background_start)?;
    let (updates, update_rx) = corvid_async::mpsc::channel(16);
    let background = background::Background::start_sdk(
        data_dir.clone(),
        update_rx,
        signal.clone(),
        ai_agents.clone(),
        platform::start,
    )?;
    let catalog =
        catalog::Catalog::start_sdk(ai_agents.clone(), snapshots, signal.clone(), updates)?;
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

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{Options, is_sdk_hosted_mode};

    #[test]
    fn version_output_uses_binary_name_and_parses() {
        let rendered = Options::command().render_version();
        assert_eq!(
            rendered.trim(),
            format!("corvid-agent-deck {}", env!("CARGO_PKG_VERSION"))
        );
        let parsed = corvid_agent_deck_ui::standalone::parse_version_response(&rendered).unwrap();
        assert_eq!(parsed.to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn sdk_hosted_mode_requires_extension_dir_and_no_standalone_flags() {
        let ext = std::path::Path::new("/tmp/ext");
        let base = Options::parse_from(["corvid-agent-deck"]);
        assert!(is_sdk_hosted_mode(&base, Some(ext)));
        assert!(!is_sdk_hosted_mode(&base, None));

        let with_state = Options::parse_from(["corvid-agent-deck", "--state-dir", "/tmp/state"]);
        assert!(!is_sdk_hosted_mode(&with_state, Some(ext)));

        let with_managed = Options::parse_from(["corvid-agent-deck", "--managed-start"]);
        assert!(!is_sdk_hosted_mode(&with_managed, Some(ext)));

        let with_refresh = Options::parse_from(["corvid-agent-deck", "--refresh-running"]);
        assert!(!is_sdk_hosted_mode(&with_refresh, Some(ext)));
    }
}
