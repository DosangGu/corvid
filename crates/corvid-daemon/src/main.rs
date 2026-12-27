#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod cli {
    use corvid_daemon::command::{mcp_cli, plugin_cli};
    use std::path::PathBuf;
    use std::process::ExitCode;

    use anyhow::Result;
    use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
    use corvid_client::daemon_control;
    use corvid_daemon::command;
    use uuid::Uuid;

    #[derive(Parser)]
    #[command(
        name = "corvidd",
        version,
        about = "Run the Corvid PTY and session daemon"
    )]
    struct Options {
        /// Override the private directory containing daemon sockets or named pipes.
        #[arg(long, global = true)]
        runtime_dir: Option<PathBuf>,
        /// Override the private directory containing daemon metadata.
        #[arg(long, global = true)]
        state_dir: Option<PathBuf>,
        #[arg(long, global = true, hide = true)]
        autostarted: bool,
        /// Disable automatic restoration of saved sessions on daemon startup.
        #[arg(long, global = true)]
        no_auto_restore: bool,
        /// Persist opt-in cold terminal snapshots across reboots and cold daemon restarts.
        #[arg(long, global = true, conflicts_with = "no_persist_snapshots")]
        persist_snapshots: bool,
        /// Disable persistent cold terminal snapshots regardless of saved policy.
        #[arg(long, global = true)]
        no_persist_snapshots: bool,
        #[command(subcommand)]
        command: Option<Command>,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Run the daemon in the foreground. This is the default.
        Daemon,
        /// Start or reuse a background daemon for a local or remote client.
        EnsureDaemon {
            #[cfg(windows)]
            #[arg(long, hide = true)]
            ssh: bool,
        },
        #[command(hide = true)]
        Upgrade {
            #[arg(long)]
            managed_ssh_from: String,
            #[arg(long)]
            expected_host: Option<Uuid>,
            #[cfg(windows)]
            #[arg(long, hide = true)]
            ssh: bool,
        },
        /// Relay the control protocol over stdio.
        Control {
            #[arg(long, required = true)]
            stdio: bool,
        },
        /// Relay the interactive writer protocol over stdio.
        TerminalRelay,
        /// Manage plugins on this host (hidden helper for remote Desktop).
        #[command(hide = true)]
        Plugin(plugin_cli::Options),
        /// Run or configure the Corvid MCP gateway.
        Mcp(mcp_cli::Options),
    }

    pub fn main() -> ExitCode {
        if let Some(code) = command::run_helper() {
            return code;
        }
        match run(parse_options()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("corvidd: {error:#}");
                ExitCode::FAILURE
            }
        }
    }

    fn parse_options() -> Options {
        // Desktop sends the standalone runtime under the pre-existing managed
        // filename. Keep its version banner compatible with older clients.
        let program = std::env::current_exe()
            .ok()
            .filter(|path| path.file_stem() == Some("corvid".as_ref()))
            .map_or("corvidd", |_| "corvid");
        let mut args = Options::command().name(program).get_matches();
        Options::from_arg_matches_mut(&mut args).unwrap_or_else(|error| error.exit())
    }

    fn run(options: Options) -> Result<()> {
        let runtime = options.runtime_dir;
        match options.command {
            None | Some(Command::Daemon) => {
                let runtime = corvid_client::runtime_path(runtime)?;
                let state = daemon_control::state_path(options.state_dir)?;
                let policy = if options.no_auto_restore {
                    corvid_daemon::AutoRestorePolicy::Off
                } else {
                    corvid_daemon::AutoRestorePolicy::from_env()
                };
                let cold_snapshots = corvid_daemon::ColdSnapshotBootOverride::from_cli_and_env(
                    options.persist_snapshots,
                    options.no_persist_snapshots,
                );
                command::run_foreground_with_options(
                    &runtime,
                    &state,
                    options.autostarted,
                    policy,
                    cold_snapshots,
                )
            }
            Some(Command::EnsureDaemon {
                #[cfg(windows)]
                ssh,
            }) => {
                let runtime = corvid_client::runtime_path(runtime)?;
                let state = daemon_control::state_path(options.state_dir)?;
                let executor = compio::runtime::Runtime::new()?;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                return executor.block_on(daemon_control::unix::ensure(
                    &runtime,
                    Some(&state),
                    |_| Ok(std::env::current_exe()?),
                ));
                #[cfg(windows)]
                executor.block_on(daemon_control::windows::ensure(
                    &runtime,
                    &state,
                    ssh,
                    None,
                    || Ok(std::env::current_exe()?),
                ))
            }
            Some(Command::Upgrade {
                managed_ssh_from,
                expected_host,
                #[cfg(windows)]
                ssh,
            }) => {
                let runtime = corvid_client::runtime_path(runtime)?;
                let executor = compio::runtime::Runtime::new()?;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                return executor.block_on(daemon_control::unix::upgrade_managed(
                    &runtime,
                    &managed_ssh_from,
                    expected_host,
                ));
                #[cfg(windows)]
                executor.block_on(daemon_control::windows::upgrade_managed(
                    &runtime,
                    &managed_ssh_from,
                    expected_host,
                    ssh,
                ))
            }
            Some(Command::Control { stdio: _ }) => {
                let runtime = corvid_client::runtime_path(runtime)?;
                compio::runtime::Runtime::new()?.block_on(corvid_client::compio_relay(&runtime))
            }
            Some(Command::TerminalRelay) => {
                let runtime = corvid_client::runtime_path(runtime)?;
                compio::runtime::Runtime::new()?.block_on(corvid_client::compio_relay_tui(&runtime))
            }
            Some(Command::Plugin(options)) => plugin_cli::run(options),
            Some(Command::Mcp(options)) => mcp_cli::run(options, runtime),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn main() -> std::process::ExitCode {
    cli::main()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn main() -> std::process::ExitCode {
    eprintln!("corvidd requires Linux, macOS, or Windows");
    std::process::ExitCode::FAILURE
}
