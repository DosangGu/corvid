use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ControlEndpoint;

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

#[derive(Clone, Debug)]
pub struct McpOptions {
    pub host_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub command: Option<McpCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpCommand {
    Serve,
    Status,
    Config,
    Install { agent: McpAgent, no_skill: bool },
    Uninstall { agent: McpAgent, no_skill: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpAgent {
    Claude,
    Codex,
    Agy,
}

impl McpAgent {
    pub fn cli_label(self) -> &'static str {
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
struct ResolvedContext {
    bound: bool,
    host_id: Option<Uuid>,
    workspace_id: Option<Uuid>,
    pane_id: Option<Uuid>,
}

trait McpTransport {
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

#[derive(Clone, Debug)]
struct AgentCliOutcome {
    success: bool,
    detail: String,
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

fn discover_providers(ctx: &ResolvedContext, transport: &dyn McpTransport) -> ProviderCatalog {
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
    let mut instruction_blocks: Vec<String> = Vec::new();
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
    let req_id = id?;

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

/// Atomically point `<store>/daemon-bin/current` at `<semver>/<arch>/corvidd`
/// when `exe_path` matches the managed daemon directory layout on Unix.
#[cfg(unix)]
pub fn update_managed_current_link(exe_path: &Path) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static CURRENT_LINK_COUNTER: AtomicU64 = AtomicU64::new(0);

    if exe_path.file_name() != Some(OsStr::new("corvidd")) {
        return None;
    }
    let arch_dir = exe_path.parent()?;
    let arch = arch_dir.file_name()?.to_str()?;
    let ver_dir = arch_dir.parent()?;
    let ver = ver_dir.file_name()?.to_str()?;
    if semver::Version::parse(ver).is_err() {
        return None;
    }
    let store_dir = ver_dir.parent()?;
    if store_dir.file_name() != Some(OsStr::new("daemon-bin")) {
        return None;
    }

    let rel_target = PathBuf::from(ver).join(arch).join("corvidd");
    let current_link = store_dir.join("current");
    let seq = CURRENT_LINK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_link = store_dir.join(format!(".current.{}.{seq}", std::process::id()));

    let _ = std::fs::remove_file(&tmp_link);
    if std::os::unix::fs::symlink(&rel_target, &tmp_link).is_err() {
        return None;
    }
    if std::fs::rename(&tmp_link, &current_link).is_err() {
        let _ = std::fs::remove_file(&tmp_link);
        return None;
    }
    Some(current_link)
}

#[cfg(not(unix))]
pub fn update_managed_current_link(_exe_path: &Path) -> Option<PathBuf> {
    None
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str()
            && let Some(stripped) = raw.strip_prefix(r"\\?\")
            && !stripped.starts_with(r"UNC\")
        {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

fn resolve_mcp_executable_for(exe: &Path) -> PathBuf {
    if let Some(current_link) = update_managed_current_link(exe) {
        return current_link;
    }
    strip_windows_verbatim(exe)
}

fn current_corvid_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("resolving current corvid executable")?;
    Ok(resolve_mcp_executable_for(&exe))
}

fn user_home_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME");
    raw.map(PathBuf::from)
        .context("HOME directory environment variable is not set")
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(unix)]
fn well_known_agent_cli_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        for rel in [
            ".local/bin",
            ".claude/local",
            ".cargo/bin",
            ".npm-global/bin",
            ".bun/bin",
            ".volta/bin",
            ".asdf/shims",
            ".local/share/mise/shims",
        ] {
            dirs.push(home.join(rel));
        }

        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(entries) = std::fs::read_dir(&nvm_versions) {
            let mut node_bins: Vec<(String, PathBuf)> = entries
                .filter_map(std::result::Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let bin = entry.path().join("bin");
                    bin.is_dir().then_some((name, bin))
                })
                .collect();
            node_bins.sort_by(|a, b| b.0.cmp(&a.0));
            dirs.extend(node_bins.into_iter().map(|(_, bin)| bin));
        }
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs
}

#[cfg(unix)]
fn resolve_agent_cli_in(
    program: &str,
    path_env: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path_env) = path_env {
        for dir in std::env::split_paths(path_env) {
            let candidate = dir.join(program);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in well_known_agent_cli_dirs(home) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
fn resolve_agent_cli_in(
    program: &str,
    path_env: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = path_env
        .map(|val| std::env::split_paths(val).collect())
        .unwrap_or_default();
    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local_appdata).join("Programs"));
    }

    let mut exts: Vec<String> = vec![".exe".to_owned()];
    if let Some(pathext) = std::env::var_os("PATHEXT") {
        for ext in pathext.to_string_lossy().split(';') {
            let trimmed = ext.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(".exe") {
                exts.push(trimmed.to_ascii_lowercase());
            }
        }
    } else {
        for ext in [".cmd", ".bat", ".com"] {
            exts.push(ext.to_owned());
        }
    }

    for dir in dirs {
        let direct = dir.join(program);
        if direct.is_file() {
            return Some(direct);
        }
        for ext in &exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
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

fn is_already_exists_error(detail: &str) -> bool {
    detail.to_ascii_lowercase().contains("already exists")
}

fn is_already_absent_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "not found",
        "does not exist",
        "no mcp server",
        "not configured",
        "no server named",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn run_agent_cli(program: &str, args: &[String]) -> Result<AgentCliOutcome> {
    let path_env = std::env::var_os("PATH");
    let home = user_home_dir().ok();
    let resolved = resolve_agent_cli_in(program, path_env.as_deref(), home.as_deref())
        .unwrap_or_else(|| PathBuf::from(program));

    let mut command = Command::new(&resolved);
    command.args(args);
    if let Some(parent) = resolved.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut entries: Vec<PathBuf> = path_env
            .as_deref()
            .map(|val| std::env::split_paths(val).collect())
            .unwrap_or_default();
        if !entries.iter().any(|entry| entry == parent) {
            entries.insert(0, parent.to_path_buf());
            if let Ok(joined) = std::env::join_paths(entries) {
                command.env("PATH", joined);
            }
        }
    }

    let output = command
        .output()
        .with_context(|| format!("running '{program}' (ensure it is installed on PATH)"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim().to_owned()
    } else {
        stdout.trim().to_owned()
    };
    Ok(AgentCliOutcome {
        success: output.status.success(),
        detail,
    })
}

fn install_with_runner(
    agent: McpAgent,
    exe_path: &Path,
    no_skill: bool,
    home: Option<&Path>,
    mut runner: impl FnMut(&str, &[String]) -> Result<AgentCliOutcome>,
) -> Result<String> {
    let (program, install_args) = build_install_command(agent, exe_path);
    let mut outcome = runner(program, &install_args)?;
    if !outcome.success && is_already_exists_error(&outcome.detail) {
        let (rm_program, rm_args) = build_uninstall_command(agent);
        let _ = runner(rm_program, &rm_args);
        outcome = runner(program, &install_args)?;
    }
    if !outcome.success {
        bail!(
            "'{program} {}' failed: {}",
            install_args.join(" "),
            outcome.detail
        );
    }

    if !no_skill {
        let home = home.context("HOME directory environment variable is not set")?;
        let skill_path = install_skill(agent, home)?;
        return Ok(format!(
            "Connected {} to Corvid MCP and installed skill at {}",
            agent.cli_label(),
            skill_path.display()
        ));
    }
    Ok(format!("Connected {} to Corvid MCP", agent.cli_label()))
}

fn uninstall_with_runner(
    agent: McpAgent,
    no_skill: bool,
    home: Option<&Path>,
    mut runner: impl FnMut(&str, &[String]) -> Result<AgentCliOutcome>,
) -> Result<String> {
    let (program, args) = build_uninstall_command(agent);
    let outcome = runner(program, &args)?;
    let already_absent = if outcome.success {
        false
    } else if is_already_absent_error(&outcome.detail) {
        true
    } else {
        bail!("'{program} {}' failed: {}", args.join(" "), outcome.detail);
    };

    let skill_removed = if !no_skill && let Some(home) = home {
        uninstall_skill(agent, home).unwrap_or(false)
    } else {
        false
    };

    Ok(match (already_absent, skill_removed) {
        (false, true) => format!(
            "Disconnected {} from Corvid MCP and removed skill",
            agent.cli_label()
        ),
        (false, false) => format!("Disconnected {} from Corvid MCP", agent.cli_label()),
        (true, true) => format!(
            "{} was already disconnected from Corvid MCP (removed skill)",
            agent.cli_label()
        ),
        (true, false) => format!(
            "{} is already disconnected from Corvid MCP",
            agent.cli_label()
        ),
    })
}

pub fn run(options: McpOptions, runtime_override: Option<PathBuf>) -> Result<u32> {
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
            let home = user_home_dir().ok();
            let message =
                install_with_runner(agent, &exe, no_skill, home.as_deref(), run_agent_cli)?;
            println!("{message}");
        }
        McpCommand::Uninstall { agent, no_skill } => {
            let home = user_home_dir().ok();
            let message = uninstall_with_runner(agent, no_skill, home.as_deref(), run_agent_cli)?;
            println!("{message}");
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

    #[cfg(unix)]
    #[test]
    fn managed_corvidd_resolves_to_stable_current_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("daemon-bin");
        let v1_dir = store.join("0.24.2/x86_64-unknown-linux-musl");
        let v2_dir = store.join("0.24.3/x86_64-unknown-linux-musl");
        std::fs::create_dir_all(&v1_dir).unwrap();
        std::fs::create_dir_all(&v2_dir).unwrap();
        let v1_bin = v1_dir.join("corvidd");
        let v2_bin = v2_dir.join("corvidd");
        std::fs::write(&v1_bin, b"v1").unwrap();
        std::fs::write(&v2_bin, b"v2").unwrap();

        let expected_link = store.join("current");
        assert_eq!(resolve_mcp_executable_for(&v1_bin), expected_link);
        assert_eq!(
            std::fs::read_link(&expected_link).unwrap(),
            PathBuf::from("0.24.2/x86_64-unknown-linux-musl/corvidd")
        );

        assert_eq!(
            update_managed_current_link(&v2_bin),
            Some(expected_link.clone())
        );
        assert_eq!(
            std::fs::read_link(&expected_link).unwrap(),
            PathBuf::from("0.24.3/x86_64-unknown-linux-musl/corvidd")
        );
    }

    #[test]
    fn non_managed_executable_keeps_path_unchanged() {
        let exe = Path::new("/usr/local/bin/corvid");
        assert_eq!(resolve_mcp_executable_for(exe), exe);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_agent_cli_finds_binary_in_user_local_bin_when_path_is_minimal() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let local_bin = tmp.path().join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let fake_agy = local_bin.join("agy");
        std::fs::write(&fake_agy, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let found = resolve_agent_cli_in("agy", Some(OsStr::new("/nonexistent")), Some(tmp.path()));
        assert_eq!(found, Some(fake_agy));
    }

    #[test]
    fn already_exists_and_already_absent_error_classifiers() {
        assert!(is_already_exists_error(
            "MCP server corvid already exists in user config"
        ));
        assert!(!is_already_exists_error("permission denied"));

        assert!(is_already_absent_error("MCP server 'corvid' not found"));
        assert!(is_already_absent_error("No MCP server named corvid"));
        assert!(is_already_absent_error("server does not exist"));
        assert!(is_already_absent_error("corvid is not configured"));
        assert!(is_already_absent_error("No server named 'corvid'"));
        assert!(!is_already_absent_error("permission denied"));
    }

    #[test]
    fn install_retries_after_remove_when_server_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = Path::new("/home/user/.local/share/corvid/daemon-bin/current");
        let calls: RefCell<Vec<(String, Vec<String>)>> = RefCell::new(Vec::new());
        let mut attempt = 0_u32;

        let message = install_with_runner(
            McpAgent::Claude,
            exe,
            false,
            Some(tmp.path()),
            |program, args| {
                calls.borrow_mut().push((program.to_owned(), args.to_vec()));
                attempt += 1;
                if attempt == 1 {
                    Ok(AgentCliOutcome {
                        success: false,
                        detail: "MCP server corvid already exists".to_owned(),
                    })
                } else {
                    Ok(AgentCliOutcome {
                        success: true,
                        detail: String::new(),
                    })
                }
            },
        )
        .unwrap();

        assert!(message.contains("Connected Claude Code"));
        let recorded = calls.borrow();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].1[1], "add");
        assert_eq!(recorded[1].1[1], "remove");
        assert_eq!(recorded[2].1[1], "add");
        assert!(skill_file_path(McpAgent::Claude, tmp.path()).exists());
    }

    #[test]
    fn uninstall_is_idempotent_when_already_absent_and_removes_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let skill = install_skill(McpAgent::Agy, tmp.path()).unwrap();
        assert!(skill.exists());

        let msg = uninstall_with_runner(McpAgent::Agy, false, Some(tmp.path()), |_, _| {
            Ok(AgentCliOutcome {
                success: false,
                detail: "MCP server 'corvid' not found".to_owned(),
            })
        })
        .unwrap();
        assert!(msg.contains("already disconnected"));
        assert!(msg.contains("removed skill"));
        assert!(!skill.exists());

        let real_err = uninstall_with_runner(McpAgent::Agy, false, Some(tmp.path()), |_, _| {
            Ok(AgentCliOutcome {
                success: false,
                detail: "permission denied".to_owned(),
            })
        });
        assert!(real_err.is_err());
    }
}
