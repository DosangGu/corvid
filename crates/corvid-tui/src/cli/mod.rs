pub(crate) mod companion;
pub(crate) mod directory_picker;
pub(crate) mod hub;
pub(crate) mod plugin;
pub(crate) mod update;
pub(crate) mod workspace;

use std::ffi::OsString;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use corvid_client::{AttachOptions, check_tty, daemon_control::state_path, host, ping};
use corvid_protocol::wire::HostInfo;
use uuid::Uuid;

use crate::runtime_path;

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ManagedAgent {
    Claude,
    Codex,
    #[value(alias = "agy")]
    Antigravity,
}

impl ManagedAgent {
    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
        }
    }
}

#[derive(Args)]
pub(crate) struct CommonAttachArgs {
    /// Start a new terminal with the user's shell.
    #[arg(long)]
    pub(crate) new: bool,
    /// Take the writer lease on an existing pane and disconnect its current writer.
    #[arg(long = "takeover", conflicts_with_all = ["new", "agent", "new_workspace", "new_tab", "argv"])]
    pub(crate) take_over: bool,
    /// Start the named provider; arguments after -- go to its CLI.
    #[arg(long, value_enum)]
    pub(crate) agent: Option<ManagedAgent>,
    /// Attach to a workspace by ID.
    #[arg(long, conflicts_with = "new_workspace")]
    pub(crate) workspace: Option<String>,
    /// Attach to a tab by ID within the workspace.
    #[arg(long, conflicts_with_all = ["new_workspace", "new_tab"])]
    pub(crate) tab: Option<String>,
    /// Attach to an exact pane within the selected workspace and tab.
    #[arg(long, requires_all = ["workspace", "tab"])]
    pub(crate) pane: Option<String>,
    /// Create a workspace with this label and open a terminal.
    #[arg(long)]
    pub(crate) new_workspace: Option<String>,
    /// Use this folder on the execution host as the workspace default.
    #[arg(long, requires = "new_workspace")]
    pub(crate) workspace_directory: Option<String>,
    /// Browse folders on the execution host before creating a workspace.
    #[arg(
        long,
        requires = "new_workspace",
        conflicts_with = "workspace_directory"
    )]
    pub(crate) browse_directory: bool,
    /// Create a tab with this label and open a terminal.
    #[arg(long)]
    pub(crate) new_tab: Option<String>,
    /// Open an existing workspace by exact name or ID.
    #[arg(value_name = "NAME_OR_ID", conflicts_with_all = ["workspace", "new_workspace"])]
    pub(crate) target: Option<String>,
    /// Program and arguments for an explicitly started terminal.
    #[arg(last = true)]
    pub(crate) argv: Vec<OsString>,
}

impl CommonAttachArgs {
    pub(crate) fn into_attach_options(
        self,
        workspace: Option<String>,
        workspace_directory: Option<String>,
    ) -> AttachOptions {
        let launch = (self.new
            || self.agent.is_some()
            || !self.argv.is_empty()
            || self.new_workspace.is_some()
            || self.new_tab.is_some())
        .then(|| {
            let mut argv = Vec::new();
            if let Some(agent) = self.agent {
                argv.push(OsString::from(agent.program()));
            }
            argv.extend(self.argv);
            argv
        });
        AttachOptions {
            remember_view: true,
            launch,
            take_over: self.take_over,
            launch_if_empty: false,
            workspace,
            tab: self.tab,
            pane: self.pane,
            new_workspace: self.new_workspace,
            workspace_directory,
            new_tab: self.new_tab,
            ..AttachOptions::default()
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum PlatformCommand {
    /// Run the daemon in the foreground.
    Daemon {
        /// Override the private directory containing daemon metadata.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        autostarted: bool,
        /// Disable automatic restoration of saved sessions on daemon startup.
        #[arg(long)]
        no_auto_restore: bool,
    },
    /// Start the background daemon if needed without attaching a terminal.
    EnsureDaemon {
        #[cfg(windows)]
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[cfg(windows)]
        #[arg(long, hide = true)]
        ssh: bool,
    },
    /// Replace the background daemon and preserve hosted terminals.
    Upgrade {
        #[arg(long, hide = true)]
        managed_ssh_from: Option<String>,
        #[arg(long, hide = true, requires = "managed_ssh_from")]
        expected_host: Option<Uuid>,
        #[cfg(windows)]
        #[arg(long, hide = true)]
        ssh: bool,
    },
    /// Attach to the live terminal, or start one explicitly.
    Attach {
        #[command(flatten)]
        common: CommonAttachArgs,
        /// Explicitly claim an additional unowned workspace for this TUI.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, value_name = "WORKSPACE_ID", conflicts_with = "take_over")]
        claim_workspace: Vec<Uuid>,
        /// Move a hidden live tab from the attached workspace.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(
            long,
            value_name = "TAB_ID",
            requires_all = ["to_workspace", "claim_workspace"],
            conflicts_with_all = ["new", "take_over", "agent", "new_workspace", "new_tab", "argv"]
        )]
        move_tab: Option<Uuid>,
        /// Destination for --move-tab. Claim it with --claim-workspace.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, value_name = "WORKSPACE_ID", requires = "move_tab")]
        to_workspace: Option<Uuid>,
        /// Start the shell in the last recorded directory if it still exists.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, requires = "new")]
        restore_cwd: bool,
        /// Milliseconds to wait for a fragmented escape sequence.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..=2000))]
        escape_delay_ms: u64,
    },
    /// Send a read-only command or relay the control protocol over stdio.
    Control {
        #[arg(long, conflicts_with = "request")]
        stdio: bool,
        #[arg(value_enum)]
        request: Option<ControlRequest>,
    },
    /// Relay the interactive writer protocol over a non-PTY SSH connection.
    #[command(hide = true)]
    TerminalRelay,
    /// Manage an explicit controller registration or acknowledge an alert.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Controller {
        #[arg(long)]
        controller_id: String,
        #[arg(long)]
        host_id: String,
        #[arg(long)]
        server_epoch: String,
        /// Reuse this ID only to obtain the result of the same command.
        #[arg(long)]
        request_id: Option<String>,
        #[command(subcommand)]
        action: ControllerAction,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ControlRequest {
    Host,
    /// Show control features and release-qualified provider profiles.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Capabilities,
    Ping,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Status,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Workspaces,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Agents,
    /// Show recorded runs and requests from earlier daemon epochs.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    History,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Attention,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Clients,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Snapshot,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Watch,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Subcommand)]
pub(crate) enum ControllerAction {
    /// Read the attached TUI's single-use pairing code from stdin.
    Pair,
    Unpair {
        #[arg(long)]
        client_id: Uuid,
        #[arg(long)]
        binding_revision: u64,
    },
    Ack {
        #[arg(long)]
        run_id: Uuid,
        #[arg(long)]
        attention_id: Uuid,
    },
    /// Select the exact managed agent in an existing registered client.
    Focus {
        #[arg(long)]
        client_id: Uuid,
        #[arg(long)]
        binding_revision: u64,
        #[arg(long)]
        run_id: Uuid,
    },
}

pub(crate) fn format_host(host: &HostInfo) -> String {
    format!(
        "host_id={}\nserver_epoch={}",
        host.host_id, host.server_epoch
    )
}

pub(crate) fn dispatch(
    command: PlatformCommand,
    runtime_dir: Option<PathBuf>,
    _started: Instant,
) -> Result<u32> {
    match command {
        PlatformCommand::Daemon {
            state_dir,
            autostarted,
            no_auto_restore,
        } => {
            let runtime = runtime_path(runtime_dir)?;
            let state = state_path(state_dir)?;
            crate::daemon::bootstrap::foreground(&runtime, &state, autostarted, no_auto_restore)
        }
        PlatformCommand::Control {
            stdio: false,
            request: Some(ControlRequest::Ping),
        } => crate::compio_ping(runtime_dir),
        PlatformCommand::Control { stdio: true, .. } => {
            let runtime = runtime_path(runtime_dir)?;
            crate::run_compio(corvid_client::compio_relay(&runtime))
        }
        PlatformCommand::TerminalRelay => {
            let runtime = runtime_path(runtime_dir)?;
            crate::run_compio(corvid_client::compio_relay_tui(&runtime))
        }
        other => crate::execute(move || execute(other, runtime_dir)),
    }
}

async fn execute(command: PlatformCommand, runtime_dir: Option<PathBuf>) -> Result<u32> {
    let runtime = if matches!(command, PlatformCommand::Attach { .. }) {
        corvid_client::tui_runtime(runtime_dir).await?
    } else {
        runtime_path(runtime_dir)?
    };
    match command {
        PlatformCommand::Daemon { .. } => {
            unreachable!("Compio daemon dispatched before the CLI executor")
        }
        PlatformCommand::Control { stdio: true, .. } => {
            unreachable!("stdio relay dispatched before the CLI executor")
        }
        PlatformCommand::TerminalRelay => {
            unreachable!("terminal relay dispatched before the CLI executor")
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        PlatformCommand::EnsureDaemon {} => crate::daemon::bootstrap::ensure_cli(&runtime)
            .await
            .map(|()| 0),
        #[cfg(windows)]
        PlatformCommand::EnsureDaemon { state_dir, ssh } => {
            let state = state_path(state_dir)?;
            crate::daemon::bootstrap::ensure_with_install(|| {
                crate::platform::windows::ensure_daemon(&runtime, &state, ssh, None)
            })
            .await?;
            Ok(0)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        PlatformCommand::Upgrade {
            managed_ssh_from: Some(version),
            expected_host,
        } => {
            corvid_client::daemon_control::unix::upgrade_managed(&runtime, &version, expected_host)
                .await
                .map(|()| 0)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        PlatformCommand::Upgrade { .. } => {
            crate::daemon::bootstrap::require_cli_daemon().await?;
            crate::platform::unix::upgrade(&runtime).await.map(|()| 0)
        }
        #[cfg(windows)]
        PlatformCommand::Upgrade {
            managed_ssh_from: Some(managed_ssh_from),
            expected_host,
            ssh,
        } => {
            crate::platform::windows::upgrade_managed(
                &runtime,
                &managed_ssh_from,
                expected_host,
                ssh,
            )
            .await?;
            Ok(0)
        }
        #[cfg(windows)]
        PlatformCommand::Upgrade { .. } => {
            crate::daemon::bootstrap::require_cli_daemon().await?;
            crate::platform::windows::upgrade_local_daemon(&runtime, false).await?;
            Ok(0)
        }
        PlatformCommand::Attach {
            mut common,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            claim_workspace,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            move_tab,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            to_workspace,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            restore_cwd,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            escape_delay_ms,
        } => {
            let workspace = crate::cli::workspace::attach_target(
                &runtime,
                common.target.take(),
                common.workspace.take(),
            )
            .await?;
            let workspace_directory = if common.browse_directory {
                check_tty()?;
                crate::daemon::bootstrap::ensure_cli(&runtime).await?;
                crate::cli::directory_picker::pick(&runtime).await?
            } else {
                common.workspace_directory.take()
            };
            if common.browse_directory && workspace_directory.is_none() {
                return Ok(0);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let options = {
                let mut options = common.into_attach_options(workspace, workspace_directory);
                options.restore_cwd = restore_cwd;
                options.escape_delay = Duration::from_millis(escape_delay_ms);
                options.claim_workspaces = claim_workspace;
                options.move_tab = move_tab.zip(to_workspace);
                options
            };
            #[cfg(windows)]
            let options = common.into_attach_options(workspace, workspace_directory);
            crate::cli::workspace::attach_existing(&runtime, options).await
        }
        PlatformCommand::Control { request, .. } => match request.unwrap_or(ControlRequest::Host) {
            ControlRequest::Host => {
                let info = host(&runtime).await?;
                println!("{}", format_host(&info));
                Ok(0)
            }
            ControlRequest::Ping => {
                ping(&runtime).await?;
                println!("pong");
                Ok(0)
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            other => crate::platform::unix::run_control_request(runtime, other).await,
        },
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        PlatformCommand::Controller {
            controller_id,
            host_id,
            server_epoch,
            request_id,
            action,
        } => {
            let scope = corvid_client::ControllerScope {
                controller_id,
                host_id,
                server_epoch,
            };
            crate::platform::unix::controller_action(&runtime, &scope, request_id, action).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use clap::Parser;
    use corvid_protocol::wire::HostInfo;

    use super::{CommonAttachArgs, ControlRequest, PlatformCommand, format_host};

    #[derive(Parser)]
    struct TestAttachCli {
        #[command(flatten)]
        attach: CommonAttachArgs,
    }

    #[derive(Parser)]
    struct TestPlatformCli {
        #[command(subcommand)]
        command: PlatformCommand,
    }

    #[test]
    fn pane_requires_workspace_and_tab() {
        assert!(TestAttachCli::try_parse_from(["corvid", "--pane", "p1"]).is_err());
        assert!(
            TestAttachCli::try_parse_from(["corvid", "--pane", "p1", "--workspace", "w1"]).is_err()
        );
    }

    #[test]
    fn tab_conflicts_with_new_workspace() {
        assert!(
            TestAttachCli::try_parse_from(["corvid", "--tab", "t1", "--new-workspace", "foo"])
                .is_err()
        );
    }

    #[test]
    fn takeover_conflicts_with_new() {
        assert!(TestAttachCli::try_parse_from(["corvid", "--takeover", "--new"]).is_err());
    }

    #[test]
    fn parses_agent_alias_and_argv_into_attach_options() {
        let parsed = TestAttachCli::try_parse_from([
            "corvid",
            "--new-tab",
            "work",
            "--agent",
            "agy",
            "--",
            "echo",
            "hi",
        ])
        .expect("valid attach args");
        let options = parsed.attach.into_attach_options(None, None);
        assert_eq!(options.new_tab.as_deref(), Some("work"));
        assert_eq!(options.agent, None);
        assert_eq!(
            options.launch,
            Some(vec![
                OsString::from("agy"),
                OsString::from("echo"),
                OsString::from("hi")
            ])
        );
    }

    #[test]
    fn format_host_uses_canonical_two_line_output() {
        let host = HostInfo {
            host_id: "h-1".into(),
            server_epoch: "e-2".into(),
        };
        assert_eq!(format_host(&host), "host_id=h-1\nserver_epoch=e-2");
    }

    #[test]
    fn upgrade_expected_host_requires_managed_ssh_from() {
        let host_id = "00000000-0000-0000-0000-000000000001";
        assert!(
            TestPlatformCli::try_parse_from(["corvid", "upgrade", "--expected-host", host_id])
                .is_err()
        );
        let parsed = TestPlatformCli::try_parse_from([
            "corvid",
            "upgrade",
            "--managed-ssh-from",
            "0.16.0",
            "--expected-host",
            host_id,
        ])
        .expect("valid managed upgrade");
        assert!(matches!(
            parsed.command,
            PlatformCommand::Upgrade {
                managed_ssh_from: Some(_),
                expected_host: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn control_parses_default_ping_and_stdio() {
        let bare = TestPlatformCli::try_parse_from(["corvid", "control"]).expect("control");
        assert!(matches!(
            bare.command,
            PlatformCommand::Control {
                stdio: false,
                request: None
            }
        ));

        let ping =
            TestPlatformCli::try_parse_from(["corvid", "control", "ping"]).expect("control ping");
        assert!(matches!(
            ping.command,
            PlatformCommand::Control {
                stdio: false,
                request: Some(ControlRequest::Ping)
            }
        ));

        assert!(TestPlatformCli::try_parse_from(["corvid", "control", "--stdio", "ping"]).is_err());
    }
}
