use std::io;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use corvid_code_guide::mcp::{
    ControlGuideTransport, GuideContext, GuideTransport, serve_mcp_stdio,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "corvid-guide",
    version,
    about = "MCP server and CLI for corvid.code-guide"
)]
struct Options {
    #[arg(long)]
    host_id: Option<Uuid>,
    #[arg(long)]
    workspace_id: Option<Uuid>,
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: GuideCommand,
}

#[derive(Subcommand)]
enum GuideCommand {
    /// Run the JSON-RPC 2.0 MCP server over stdio.
    Mcp,
    /// Read the active reading request for the current workspace.
    GetReadingRequest,
    /// Create a walkthrough from JSON payload.
    CreateWalkthrough {
        #[arg(long)]
        json: String,
    },
    /// Upsert a walkthrough step from JSON payload.
    UpsertStep {
        #[arg(long)]
        json: String,
    },
    /// Move the live spotlight in Code Reader.
    FocusCode {
        #[arg(long)]
        session_id: Option<Uuid>,
        #[arg(long)]
        path: String,
        #[arg(long)]
        start_line: u32,
        #[arg(long)]
        end_line: Option<u32>,
        #[arg(long)]
        anchor_text: Option<String>,
        #[arg(long)]
        explanation: Option<String>,
    },
    /// Read the user's current Code Reader context.
    GetReaderContext,
    /// List line-anchored question pins for a session.
    ListQuestions {
        #[arg(long)]
        session_id: Uuid,
    },
    /// Mark a user question pin as resolved.
    ResolveQuestion {
        #[arg(long)]
        session_id: Uuid,
        #[arg(long)]
        question_id: String,
        #[arg(long)]
        answer: Option<String>,
    },
}

fn main() -> Result<()> {
    let options = Options::parse();
    let ctx = GuideContext::from_env_and_overrides(
        options.host_id,
        options.workspace_id,
        options.runtime_dir,
    )?;
    let default_ws = ctx.workspace_id;
    let default_pane = ctx.pane_id;
    let transport = ControlGuideTransport::new(ctx);

    match options.command {
        GuideCommand::Mcp => {
            let stdin = io::stdin().lock();
            let stdout = io::stdout().lock();
            serve_mcp_stdio(stdin, stdout, default_ws, default_pane, &transport)
        }
        GuideCommand::GetReadingRequest => {
            let ws = default_ws.ok_or_else(|| anyhow::anyhow!("CORVID_WORKSPACE_ID not set"))?;
            print_json(transport.call("get_reading_request", json!({ "workspace_id": ws }))?)
        }
        GuideCommand::CreateWalkthrough { json } => {
            let payload: Value = serde_json::from_str(&json)?;
            print_json(transport.call("create_walkthrough", payload)?)
        }
        GuideCommand::UpsertStep { json } => {
            let payload: Value = serde_json::from_str(&json)?;
            print_json(transport.call("upsert_step", payload)?)
        }
        GuideCommand::FocusCode {
            session_id,
            path,
            start_line,
            end_line,
            anchor_text,
            explanation,
        } => {
            if session_id.is_none() && default_ws.is_none() {
                anyhow::bail!("--session-id or CORVID_WORKSPACE_ID is required");
            }
            print_json(transport.call(
                "focus_code",
                json!({
                    "session_id": session_id,
                    "workspace_id": default_ws,
                    "source_pane_id": default_pane,
                    "target": {
                        "relative_path": path,
                        "start_line": start_line,
                        "end_line": end_line.unwrap_or(start_line),
                        "anchor_text": anchor_text,
                    },
                    "explanation": explanation,
                    "dim_surrounding": true,
                }),
            )?)
        }
        GuideCommand::GetReaderContext => {
            let ws = default_ws.ok_or_else(|| anyhow::anyhow!("CORVID_WORKSPACE_ID not set"))?;
            print_json(transport.call("get_reader_context", json!({ "workspace_id": ws }))?)
        }
        GuideCommand::ListQuestions { session_id } => {
            print_json(transport.call("list_user_questions", json!({ "session_id": session_id }))?)
        }
        GuideCommand::ResolveQuestion {
            session_id,
            question_id,
            answer,
        } => print_json(transport.call(
            "resolve_user_question",
            json!({
                "session_id": session_id,
                "question_id": question_id,
                "answer": answer,
            }),
        )?),
    }
}

fn print_json(value: Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
