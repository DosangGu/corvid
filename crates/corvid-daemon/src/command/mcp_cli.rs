use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use corvid_client::mcp::{self, McpAgent, McpCommand, McpOptions};
use uuid::Uuid;

#[derive(Args)]
pub struct Options {
    /// Override target Corvid host ID (defaults to CORVID_HOST_ID).
    #[arg(long)]
    host_id: Option<Uuid>,
    /// Override target Corvid workspace ID (defaults to CORVID_WORKSPACE_ID).
    #[arg(long)]
    workspace_id: Option<Uuid>,
    /// Keep cached MCP tool schemas available for long-lived shared MCP servers before Corvid starts.
    #[arg(long)]
    shared: bool,
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Run the JSON-RPC 2.0 MCP server over stdio (default).
    Serve,
    /// Inspect detected Corvid context, active providers, and agent setup.
    Status,
    /// Print copyable MCP configuration snippets for supported AI CLIs.
    Config,
    /// Register `corvid mcp` (and optional Skill) with an AI CLI without overwriting existing MCPs.
    Install {
        #[arg(value_enum)]
        agent: CliAgent,
        /// Skip installing the `corvid-code-reader` SKILL.md alongside MCP registration.
        #[arg(long)]
        no_skill: bool,
        /// Register `corvid mcp --shared` for long-lived shared MCP servers.
        #[arg(long)]
        shared: bool,
    },
    /// Remove `corvid` MCP registration (and Skill) from an AI CLI.
    Uninstall {
        #[arg(value_enum)]
        agent: CliAgent,
        /// Keep the `corvid-code-reader` SKILL.md installed.
        #[arg(long)]
        no_skill: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CliAgent {
    Claude,
    Codex,
    Agy,
}

impl From<CliAgent> for McpAgent {
    fn from(agent: CliAgent) -> Self {
        match agent {
            CliAgent::Claude => Self::Claude,
            CliAgent::Codex => Self::Codex,
            CliAgent::Agy => Self::Agy,
        }
    }
}

pub fn run(options: Options, runtime_override: Option<PathBuf>) -> Result<()> {
    let command = options.command.map(|cmd| match cmd {
        CliCommand::Serve => McpCommand::Serve,
        CliCommand::Status => McpCommand::Status,
        CliCommand::Config => McpCommand::Config,
        CliCommand::Install {
            agent,
            no_skill,
            shared,
        } => McpCommand::Install {
            agent: McpAgent::from(agent),
            no_skill,
            shared,
        },
        CliCommand::Uninstall { agent, no_skill } => McpCommand::Uninstall {
            agent: McpAgent::from(agent),
            no_skill,
        },
    });
    let _ = mcp::run(
        McpOptions {
            host_id: options.host_id,
            workspace_id: options.workspace_id,
            shared: options.shared,
            command,
        },
        runtime_override,
    )?;
    Ok(())
}
