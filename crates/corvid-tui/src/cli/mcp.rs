use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use corvid_client::ControlEndpoint;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const CORVID_MCP_SERVICE_ID: &str = "corvid.mcp.v1";

const CODE_READER_SKILL_MD: &str = r#"---
name: corvid-code-reader
description: >-
  Guide code walkthroughs, explanations, and PR/diff reviews using Corvid Code
  Reader when running inside a Corvid workspace.
---

# Corvid Code Reader Workflow

Only activate this skill when the `corvid` MCP server exposes `focus_code`,
`create_walkthrough`, and `get_reader_context`. Outside Corvid (when those tools
are absent), proceed with a normal text response.

## When Explaining Code
- Do **not** call `focus_code` during routine internal file exploration.
- When you are ready to walk the user through a specific symbol, bug, or control
  flow, call `focus_code` with `target` (`relative_path`, `start_line`,
  `end_line`, and optional `anchor_text`) plus a concise `explanation`.

## Multi-Step Code Tours & PR Reviews
1. Plan a comprehension-ordered sequence (entry point -> state transitions ->
   edge cases -> tests).
2. Call `create_walkthrough` with ordered steps and verified line anchors.
3. Advance `focus_code` as you explain each step, and check `get_reader_context`
   or `list_user_questions` if the user inspects another file or pins a
   line-anchored question.
"#;

#[derive(Args)]
pub(crate) struct Options {
    /// Override target Corvid host ID (defaults to CORVID_HOST_ID).
    #[arg(long)]
    host_id: Option<Uuid>,
    /// Override target Corvid workspace ID (defaults to CORVID_WORKSPACE_ID).
    #[arg(long)]
    workspace_id: Option<Uuid>,
    #[command(subcommand)]
    command: Option<McpCommand>,
}

#[derive(Subcommand)]
enum McpCommand {
    /// Run the JSON-RPC 2.0 MCP server over stdio (default).
    Serve,
    /// Inspect detected Corvid context, active providers, and agent setup.
    Status,
    /// Print copyable MCP configuration snippets for supported AI CLIs.
    Config,
    /// Register `corvid mcp` (and optional Skill) with an AI CLI without overwriting existing MCPs.
    Install {
        #[arg(value_enum)]
        agent: McpAgent,
        /// Skip installing the `corvid-code-reader` SKILL.md alongside MCP registration.
        #[arg(long)]
        no_skill: bool,
    },
    /// Remove `corvid` MCP registration (and Skill) from an AI CLI.
    Uninstall {
        #[arg(value_enum)]
        agent: McpAgent,
        /// Keep the `corvid-code-reader` SKILL.md installed.
        #[arg(long)]
        no_skill: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum McpAgent {
    Claude,
    Codex,
    Agy,
}

impl McpAgent {
    fn cli_label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
        }
    }

    fn skill_rel_dir(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &[".claude", "skills", "corvid-code-reader"],
            Self::Codex => &[".codex", "skills", "corvid-code-reader"],
            Self::Agy => &[".gemini", "config", "skills", "corvid-code-reader"],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedContext {
    pub(crate) bound: bool,
    pub(crate) host_id: Option<Uuid>,
    pub(crate) workspace_id: Option<Uuid>,
    pub(crate) pane_id: Option<Uuid>,
}

pub(crate) trait McpTransport {
    fn call(
        &self,
        host_id: Option<Uuid>,
        service_id: &str,
        method: &str,
        payload: Value,
    ) -> Result<Value>;
}

struct ControlMcpTransport {
    runtime_dir: PathBuf,
}

impl McpTransport for ControlMcpTransport {
    fn call(
        &self,
        host_id: Option<Uuid>,
        service_id: &str,
        method: &str,
        payload: Value,
    ) -> Result<Value> {
        let payload_json = serde_json::to_vec(&payload)?;
        let endpoint = ControlEndpoint::Local(self.runtime_dir.clone());
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        let resp = corvid_async::task::block_on(async move {
            endpoint
                .call_remote_service(
                    Some("corvid.mcp"),
                    host_id,
                    &service_id,
                    &method,
                    payload_json,
                )
                .await
        })??;
        if !resp.ok {
            bail!(
                "{}: {}",
                resp.error_code.unwrap_or_else(|| "ServiceError".into()),
                resp.error_message
                    .unwrap_or_else(|| "request failed".into())
            );
        }
        if resp.payload_json.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&resp.payload_json)?)
    }
}

#[derive(Clone, Debug, Default)]
struct ProviderCatalog {
    tools: Vec<Value>,
    tool_routes: HashMap<String, String>,
    instructions: Option<String>,
}

fn env_uuid(key: &str) -> Option<Uuid> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .and_then(|v| Uuid::parse_str(&v).ok())
}

fn resolve_runtime_dir(runtime_override: Option<PathBuf>) -> Result<PathBuf> {
    match runtime_override {
        Some(dir) => Ok(dir),
        None => Ok(corvid_protocol::paths::daemon_runtime(None)
            .context("resolving Corvid daemon runtime directory")?
            .path()
            .to_path_buf()),
    }
}

fn resolve_context(
    cli_host: Option<Uuid>,
    cli_ws: Option<Uuid>,
    env_host: Option<Uuid>,
    env_ws: Option<Uuid>,
    env_pane: Option<Uuid>,
    cwd: Option<&str>,
    transport: &dyn McpTransport,
) -> ResolvedContext {
    let host_id = cli_host.or(env_host);
    let ws = cli_ws.or(env_ws);
    if let Some(workspace_id) = ws {
        return ResolvedContext {
            bound: true,
            host_id,
            workspace_id: Some(workspace_id),
            pane_id: env_pane,
        };
    }

    #[derive(Deserialize)]
    struct ActiveAgentResp {
        workspace_id: Option<Uuid>,
        pane_id: Option<Uuid>,
    }
    let query = json!({ "cwd": cwd });
    if let Ok(val) = transport.call(None, CORVID_MCP_SERVICE_ID, "resolve_active_agent", query)
        && let Ok(parsed) = serde_json::from_value::<ActiveAgentResp>(val)
        && let Some(workspace_id) = parsed.workspace_id
    {
        return ResolvedContext {
            bound: true,
            host_id,
            workspace_id: Some(workspace_id),
            pane_id: parsed.pane_id,
        };
    }

    ResolvedContext {
        bound: false,
        host_id: None,
        workspace_id: None,
        pane_id: None,
    }
}

fn discover_providers(ctx: &ResolvedMcpContext, transport: &dyn McpTransport) -> ProviderCatalog {
    if !ctx.bound {
        return ProviderCatalog::default();
    }
    #[derive(Deserialize)]
    struct ProviderListResp {
        #[serde(default)]
        providers: Vec<ProviderItem>,
    }
    #[derive(Deserialize)]
    struct ProviderItem {
        service_id: String,
    }
    #[derive(Deserialize)]
    struct ListToolsResp {
        #[serde(default)]
        instructions: Option<String>,
        #[serde(default)]
        tools: Vec<Value>,
    }

    let Ok(raw) = transport.call(None, CORVID_MCP_SERVICE_ID, "list_providers", json!({})) else {
        return ProviderCatalog::default();
    };
    let Ok(list) = serde_json::from_value::<ProviderListResp>(raw) else {
        return ProviderCatalog::default();
    };

    let mut catalog = ProviderCatalog::default();
    let mut instruction_blocks = Vec::new();
    for provider in list.providers {
        let Ok(resp) = transport.call(
            ctx.host_id,
            &provider.service_id,
            "mcp.list_tools",
            json!({}),
        ) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_value::<ListToolsResp>(resp) else {
            continue;
        };
        if let Some(instr) = parsed
            .instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            instruction_blocks.push(instr.to_owned());
        }
        for tool in parsed.tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                catalog
                    .tool_routes
                    .insert(name.to_owned(), provider.service_id.clone());
                catalog.tools.push(tool);
            }
        }
    }
    if !instruction_blocks.is_empty() {
        catalog.instructions = Some(instruction_blocks.join("\n\n"));
    }
    catalog
}

type ResolvedMcpContext = ResolvedContext;

fn handle_mcp_message(
    msg: &Value,
    ctx: &ResolvedContext,
    catalog: &mut ProviderCatalog,
    transport: &dyn McpTransport,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" || id.is_none() {
        return None;
    }
    let req_id = id.expect("checked Some above");

    let result = match method {
        "initialize" => {
            if ctx.bound && catalog.tools.is_empty() {
                *catalog = discover_providers(ctx, transport);
            }
            let mut init = json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "corvid",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            if let Some(instructions) = &catalog.instructions
                && let Some(obj) = init.as_object_mut()
            {
                obj.insert("instructions".to_owned(), json!(instructions));
            }
            Ok(init)
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            if ctx.bound {
                *catalog = discover_providers(ctx, transport);
            }
            Ok(json!({ "tools": catalog.tools }))
        }
        "tools/call" => {
            if !ctx.bound {
                Err(anyhow::anyhow!(
                    "corvid MCP tools are only active inside a Corvid workspace"
                ))
            } else {
                let tool = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !catalog.tool_routes.contains_key(tool) {
                    *catalog = discover_providers(ctx, transport);
                }
                match catalog.tool_routes.get(tool) {
                    Some(service_id) => transport
                        .call(
                            ctx.host_id,
                            service_id,
                            "mcp.call_tool",
                            json!({
                                "name": tool,
                                "arguments": arguments,
                                "context": {
                                    "host_id": ctx.host_id,
                                    "workspace_id": ctx.workspace_id,
                                    "pane_id": ctx.pane_id,
                                }
                            }),
                        )
                        .map(|value| {
                            json!({
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&value).unwrap_or_default()
                                }]
                            })
                        }),
                    None => Err(anyhow::anyhow!("unknown MCP tool '{tool}'")),
                }
            }
        }
        other => Err(anyhow::anyhow!("unknown JSON-RPC method '{other}'")),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32000, "message": err.to_string() }
        }),
    })
}

fn serve_mcp_stdio(
    reader: impl BufRead,
    mut writer: impl Write,
    ctx: &ResolvedContext,
    transport: &dyn McpTransport,
) -> Result<()> {
    let mut catalog = discover_providers(ctx, transport);
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {err}") }
                });
                serde_json::to_writer(&mut writer, &err_resp)?;
                writeln!(writer)?;
                writer.flush()?;
                continue;
            }
        };
        if let Some(resp) = handle_mcp_message(&parsed, ctx, &mut catalog, transport) {
            serde_json::to_writer(&mut writer, &resp)?;
            writeln!(writer)?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn current_corvid_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("resolving current corvid executable")?;
    Ok(dunce::canonicalize(&exe).unwrap_or(exe))
}

fn user_home_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME");
    raw.map(PathBuf::from)
        .context("HOME directory environment variable is not set")
}

fn build_install_command(agent: McpAgent, exe_path: &Path) -> (&'static str, Vec<String>) {
    let exe = exe_path.to_string_lossy().into_owned();
    match agent {
        McpAgent::Claude => (
            "claude",
            vec![
                "mcp".into(),
                "add".into(),
                "--scope".into(),
                "user".into(),
                "corvid".into(),
                "--".into(),
                exe,
                "mcp".into(),
            ],
        ),
        McpAgent::Codex => (
            "codex",
            vec![
                "mcp".into(),
                "add".into(),
                "corvid".into(),
                "--".into(),
                exe,
                "mcp".into(),
            ],
        ),
        McpAgent::Agy => (
            "agy",
            vec![
                "mcp".into(),
                "add".into(),
                "corvid".into(),
                "--".into(),
                exe,
                "mcp".into(),
            ],
        ),
    }
}

fn build_uninstall_command(agent: McpAgent) -> (&'static str, Vec<String>) {
    match agent {
        McpAgent::Claude => (
            "claude",
            vec![
                "mcp".into(),
                "remove".into(),
                "--scope".into(),
                "user".into(),
                "corvid".into(),
            ],
        ),
        McpAgent::Codex => (
            "codex",
            vec!["mcp".into(), "remove".into(), "corvid".into()],
        ),
        McpAgent::Agy => ("agy", vec!["mcp".into(), "remove".into(), "corvid".into()]),
    }
}

fn skill_file_path(agent: McpAgent, home: &Path) -> PathBuf {
    let mut path = home.to_path_buf();
    for seg in agent.skill_rel_dir() {
        path.push(seg);
    }
    path.push("SKILL.md");
    path
}

fn install_skill(agent: McpAgent, home: &Path) -> Result<PathBuf> {
    let path = skill_file_path(agent, home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating skill directory {}", parent.display()))?;
    }
    std::fs::write(&path, CODE_READER_SKILL_MD)
        .with_context(|| format!("writing skill file {}", path.display()))?;
    Ok(path)
}

fn uninstall_skill(agent: McpAgent, home: &Path) -> Result<bool> {
    let path = skill_file_path(agent, home);
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&path)
        .with_context(|| format!("removing skill file {}", path.display()))?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(true)
}

fn run_agent_cli(program: &str, args: &[String]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running '{program}' (ensure it is installed on PATH)"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("'{program} {}' failed: {detail}", args.join(" "));
    }
    Ok(())
}

pub(crate) fn run(options: Options, runtime_override: Option<PathBuf>) -> Result<u32> {
    let runtime_dir = resolve_runtime_dir(runtime_override)?;
    let transport = ControlMcpTransport {
        runtime_dir: runtime_dir.clone(),
    };
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let ctx = resolve_context(
        options.host_id,
        options.workspace_id,
        env_uuid("CORVID_HOST_ID"),
        env_uuid("CORVID_WORKSPACE_ID"),
        env_uuid("CORVID_PANE_ID"),
        cwd.as_deref(),
        &transport,
    );

    match options.command.unwrap_or(McpCommand::Serve) {
        McpCommand::Serve => {
            let stdin = io::stdin().lock();
            let stdout = io::stdout().lock();
            serve_mcp_stdio(stdin, stdout, &ctx, &transport)?;
        }
        McpCommand::Status => {
            let exe = current_corvid_executable()?;
            let catalog = discover_providers(&ctx, &transport);
            let tool_names: Vec<&str> = catalog
                .tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect();
            println!("Executable: {}", exe.display());
            println!("Runtime dir: {}", runtime_dir.display());
            println!(
                "Context: {}",
                if ctx.bound {
                    let host_label = if ctx.host_id.is_some() {
                        "remote"
                    } else {
                        "local"
                    };
                    let pane_label = if ctx.pane_id.is_some() { "set" } else { "none" };
                    format!("bound (host={host_label}, pane={pane_label})")
                } else {
                    "unbound (inactive outside Corvid)".to_owned()
                }
            );
            println!(
                "Exposed tools ({}): {}",
                tool_names.len(),
                tool_names.join(", ")
            );
            if let Ok(home) = user_home_dir() {
                for agent in [McpAgent::Claude, McpAgent::Codex, McpAgent::Agy] {
                    let skill = skill_file_path(agent, &home);
                    println!(
                        "Skill ({}): {}",
                        agent.cli_label(),
                        if skill.exists() {
                            skill.display().to_string()
                        } else {
                            "not installed".to_owned()
                        }
                    );
                }
            }
        }
        McpCommand::Config => {
            let exe = current_corvid_executable()?;
            let exe_str = exe.to_string_lossy();
            println!("MCP JSON (Claude Code / Antigravity):");
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "mcpServers": {
                        "corvid": {
                            "command": exe_str,
                            "args": ["mcp"]
                        }
                    }
                }))?
            );
            println!("\nCodex CLI:");
            println!("  codex mcp add corvid -- \"{exe_str}\" mcp");
        }
        McpCommand::Install { agent, no_skill } => {
            let exe = current_corvid_executable()?;
            let (program, args) = build_install_command(agent, &exe);
            run_agent_cli(program, &args)?;
            if !no_skill {
                let home = user_home_dir()?;
                let skill_path = install_skill(agent, &home)?;
                println!(
                    "Connected {} to Corvid MCP and installed skill at {}",
                    agent.cli_label(),
                    skill_path.display()
                );
            } else {
                println!("Connected {} to Corvid MCP", agent.cli_label());
            }
        }
        McpCommand::Uninstall { agent, no_skill } => {
            let (program, args) = build_uninstall_command(agent);
            run_agent_cli(program, &args)?;
            if !no_skill && let Ok(home) = user_home_dir() {
                let _ = uninstall_skill(agent, &home);
            }
            println!("Disconnected {} from Corvid MCP", agent.cli_label());
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    type CallRecord = (Option<Uuid>, String, String, Value);

    struct MockTransport {
        providers: Vec<Value>,
        tools_by_service: HashMap<String, Value>,
        active_agent: Option<(Uuid, Uuid)>,
        calls: RefCell<Vec<CallRecord>>,
    }

    impl McpTransport for MockTransport {
        fn call(
            &self,
            host_id: Option<Uuid>,
            service_id: &str,
            method: &str,
            payload: Value,
        ) -> Result<Value> {
            self.calls.borrow_mut().push((
                host_id,
                service_id.to_owned(),
                method.to_owned(),
                payload,
            ));
            match (service_id, method) {
                (CORVID_MCP_SERVICE_ID, "resolve_active_agent") => Ok(match self.active_agent {
                    Some((ws, pane)) => json!({ "workspace_id": ws, "pane_id": pane }),
                    None => json!({ "workspace_id": null, "pane_id": null }),
                }),
                (CORVID_MCP_SERVICE_ID, "list_providers") => {
                    Ok(json!({ "providers": self.providers }))
                }
                (svc, "mcp.list_tools") => self
                    .tools_by_service
                    .get(svc)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing service {svc}")),
                (svc, "mcp.call_tool") => Ok(json!({ "routed_to": svc })),
                _ => bail!("unexpected call {service_id}::{method}"),
            }
        }
    }

    #[test]
    fn outside_corvid_exposes_no_tools_or_instructions() {
        let transport = MockTransport {
            providers: vec![
                json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" }),
            ],
            tools_by_service: HashMap::new(),
            active_agent: None,
            calls: RefCell::new(Vec::new()),
        };
        let ctx = resolve_context(None, None, None, None, None, Some("/tmp"), &transport);
        assert!(!ctx.bound);

        let mut catalog = discover_providers(&ctx, &transport);
        let init = handle_mcp_message(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
            &ctx,
            &mut catalog,
            &transport,
        )
        .unwrap();
        assert!(init["result"].get("instructions").is_none());

        let list = handle_mcp_message(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            &ctx,
            &mut catalog,
            &transport,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"], json!([]));
    }

    #[test]
    fn aggregates_multiple_plugin_providers_and_routes_calls_with_context() {
        let ws = Uuid::new_v4();
        let pane = Uuid::new_v4();
        let mut tools_by_service = HashMap::new();
        tools_by_service.insert(
            "code.guide.v1".to_owned(),
            json!({
                "instructions": "Guide instructions",
                "tools": [{ "name": "focus_code" }]
            }),
        );
        tools_by_service.insert(
            "diagram.preview.v1".to_owned(),
            json!({
                "instructions": "Diagram instructions",
                "tools": [{ "name": "render_mermaid" }]
            }),
        );
        let transport = MockTransport {
            providers: vec![
                json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" }),
                json!({ "plugin_id": "community.diagrams", "service_id": "diagram.preview.v1" }),
            ],
            tools_by_service,
            active_agent: None,
            calls: RefCell::new(Vec::new()),
        };
        let ctx = resolve_context(None, None, None, Some(ws), Some(pane), None, &transport);
        assert!(ctx.bound);

        let mut catalog = discover_providers(&ctx, &transport);
        let init = handle_mcp_message(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
            &ctx,
            &mut catalog,
            &transport,
        )
        .unwrap();
        let instr = init["result"]["instructions"].as_str().unwrap();
        assert!(instr.contains("Guide instructions"));
        assert!(instr.contains("Diagram instructions"));

        let list = handle_mcp_message(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            &ctx,
            &mut catalog,
            &transport,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);

        let call = handle_mcp_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "render_mermaid",
                    "arguments": { "source": "graph TD; A-->B;" }
                }
            }),
            &ctx,
            &mut catalog,
            &transport,
        )
        .unwrap();
        let text = call["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("diagram.preview.v1"));
        let calls = transport.calls.borrow();
        let last = calls.last().unwrap();
        assert_eq!(last.1, "diagram.preview.v1");
        assert_eq!(last.2, "mcp.call_tool");
        assert_eq!(last.3["context"]["workspace_id"], ws.to_string());
        assert_eq!(last.3["context"]["pane_id"], pane.to_string());
    }

    #[test]
    fn builds_additive_agent_commands_and_installs_skill_files() {
        let exe = Path::new("/Applications/Corvid.app/Contents/MacOS/corvid");
        let (prog, args) = build_install_command(McpAgent::Claude, exe);
        assert_eq!(prog, "claude");
        assert_eq!(
            args,
            vec![
                "mcp",
                "add",
                "--scope",
                "user",
                "corvid",
                "--",
                "/Applications/Corvid.app/Contents/MacOS/corvid",
                "mcp",
            ]
        );
        let (agy_prog, agy_args) = build_install_command(McpAgent::Agy, exe);
        assert_eq!(agy_prog, "agy");
        assert_eq!(agy_args[..4], ["mcp", "add", "corvid", "--"]);

        let tmp = tempfile::tempdir().unwrap();
        let installed = install_skill(McpAgent::Agy, tmp.path()).unwrap();
        assert!(installed.ends_with(".gemini/config/skills/corvid-code-reader/SKILL.md"));
        let content = std::fs::read_to_string(&installed).unwrap();
        assert!(content.contains("Only activate this skill when"));
        assert!(uninstall_skill(McpAgent::Agy, tmp.path()).unwrap());
        assert!(!installed.exists());
    }
}
