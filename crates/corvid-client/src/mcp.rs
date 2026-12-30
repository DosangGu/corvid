use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use corvid_protocol::paths::{StateRole, state_directory};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ControlEndpoint;

const CORVID_MCP_SERVICE_ID: &str = "corvid.mcp.v1";
const CATALOG_WATCH_INTERVAL: Duration = Duration::from_secs(2);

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
   if the user inspects another file.
"#;

#[derive(Clone, Debug)]
pub struct McpOptions {
    pub host_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub shared: bool,
    pub command: Option<McpCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpCommand {
    Serve,
    Status,
    Config,
    Install {
        agent: McpAgent,
        no_skill: bool,
        shared: bool,
    },
    Uninstall {
        agent: McpAgent,
        no_skill: bool,
    },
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
enum BindingMode {
    Pinned {
        host_id: Option<Uuid>,
        workspace_id: Uuid,
        pane_id: Option<Uuid>,
    },
    Dynamic {
        host_id: Option<Uuid>,
        cwd: Option<String>,
        shared: bool,
    },
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

trait McpTransport {
    fn call<'a>(
        &'a self,
        host_id: Option<Uuid>,
        service_id: &'a str,
        method: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>>;
}

struct ControlMcpTransport {
    runtime_dir: PathBuf,
}

impl McpTransport for ControlMcpTransport {
    fn call<'a>(
        &'a self,
        host_id: Option<Uuid>,
        service_id: &'a str,
        method: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let payload_json = serde_json::to_vec(&payload)?;
            let endpoint = ControlEndpoint::Local(self.runtime_dir.clone());
            let resp = endpoint
                .call_remote_service(
                    Some("corvid.mcp"),
                    host_id,
                    service_id,
                    method,
                    payload_json,
                )
                .await?;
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
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ProviderCatalog {
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_routes: HashMap<String, String>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ActiveAgentResp {
    #[serde(default)]
    workspace_id: Option<Uuid>,
    #[serde(default)]
    pane_id: Option<Uuid>,
    #[serde(default)]
    live_agent_count: Option<usize>,
}

#[derive(Clone, Debug)]
struct McpSessionState {
    binding: BindingMode,
    client_name: Option<String>,
    client_supports_roots: bool,
    roots: Vec<String>,
    initialized: bool,
    next_server_req_id: u64,
    pending_roots_req_ids: HashSet<String>,
    catalog: ProviderCatalog,
    last_fingerprint: Option<String>,
    cache_path: Option<PathBuf>,
}

impl McpSessionState {
    fn new(binding: BindingMode, cache_path: Option<PathBuf>) -> Self {
        Self {
            binding,
            client_name: None,
            client_supports_roots: false,
            roots: Vec::new(),
            initialized: false,
            next_server_req_id: 1,
            pending_roots_req_ids: HashSet::new(),
            catalog: ProviderCatalog::default(),
            last_fingerprint: None,
            cache_path,
        }
    }

    fn alloc_roots_list_request(&mut self) -> Value {
        let req_id = format!("corvid-roots-{}", self.next_server_req_id);
        self.next_server_req_id += 1;
        self.pending_roots_req_ids.insert(req_id.clone());
        json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "roots/list",
            "params": {}
        })
    }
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

fn env_bool(key: &str) -> bool {
    std::env::var(key).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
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

fn default_catalog_cache_path() -> Option<PathBuf> {
    state_directory(StateRole::Daemon, None)
        .ok()
        .map(|dir| dir.join("mcp-catalog-cache.json"))
}

fn build_initial_binding(
    cli_host: Option<Uuid>,
    cli_ws: Option<Uuid>,
    env_host: Option<Uuid>,
    env_ws: Option<Uuid>,
    env_pane: Option<Uuid>,
    cwd: Option<String>,
    shared: bool,
) -> BindingMode {
    let host_id = cli_host.or(env_host);
    if let Some(workspace_id) = cli_ws.or(env_ws) {
        BindingMode::Pinned {
            host_id,
            workspace_id,
            pane_id: env_pane,
        }
    } else {
        BindingMode::Dynamic {
            host_id,
            cwd,
            shared,
        }
    }
}

fn load_catalog_cache(path: &Path) -> Option<ProviderCatalog> {
    let bytes = std::fs::read(path).ok()?;
    let catalog: ProviderCatalog = serde_json::from_slice(&bytes).ok()?;
    (!catalog.tools.is_empty()).then_some(catalog)
}

fn save_catalog_cache(path: &Path, catalog: &ProviderCatalog) {
    if catalog.tools.is_empty() {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(catalog) else {
        return;
    };
    let tmp = parent.join(format!(".mcp-catalog-cache.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_err() {
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn catalog_fingerprint(catalog: &ProviderCatalog) -> String {
    serde_json::to_string(&json!({
        "instructions": catalog.instructions,
        "tools": catalog.tools,
    }))
    .unwrap_or_default()
}

fn percent_decode_bytes(input: &str) -> String {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut idx = 0;
    while idx < raw.len() {
        if raw[idx] == b'%'
            && idx + 2 < raw.len()
            && let Ok(hex_str) = std::str::from_utf8(&raw[idx + 1..idx + 3])
            && let Ok(byte) = u8::from_str_radix(hex_str, 16)
        {
            out.push(byte);
            idx += 3;
            continue;
        }
        out.push(raw[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn file_uri_to_path(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = if let Some(after_local) = rest.strip_prefix("localhost/") {
            format!("/{after_local}")
        } else if rest.starts_with('/') {
            rest.to_owned()
        } else {
            return None;
        };
        let mut decoded = percent_decode_bytes(&path_part);
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded.remove(0);
        }
        (!decoded.is_empty()).then_some(decoded)
    } else if Path::new(trimmed).is_absolute() {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn extract_relative_path_hint(args: &Value) -> Option<String> {
    let candidates = [
        args.get("target")
            .and_then(|t| t.get("relative_path"))
            .and_then(Value::as_str),
        args.get("steps")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|step| step.get("target"))
            .and_then(|t| t.get("relative_path"))
            .and_then(Value::as_str),
        args.get("relative_path").and_then(Value::as_str),
        args.get("path").and_then(Value::as_str),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn resolve_dynamic_agent(
    state: &McpSessionState,
    cwd: Option<&str>,
    relative_path_hint: Option<&str>,
    transport: &dyn McpTransport,
) -> Result<ActiveAgentResp> {
    let query = json!({
        "cwd": cwd,
        "roots": state.roots,
        "client_name": state.client_name,
        "relative_path_hint": relative_path_hint,
    });
    let val = transport
        .call(None, CORVID_MCP_SERVICE_ID, "resolve_active_agent", query)
        .await?;
    Ok(serde_json::from_value(val)?)
}

fn agent_is_active(resp: &ActiveAgentResp) -> bool {
    resp.workspace_id.is_some() || resp.live_agent_count.is_some_and(|count| count > 0)
}

async fn discover_live_providers(
    host_id: Option<Uuid>,
    transport: &dyn McpTransport,
) -> Result<ProviderCatalog> {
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

    let raw = transport
        .call(None, CORVID_MCP_SERVICE_ID, "list_providers", json!({}))
        .await?;
    let list: ProviderListResp = serde_json::from_value(raw)?;

    let mut catalog = ProviderCatalog::default();
    let mut instruction_blocks: Vec<String> = Vec::new();
    for provider in list.providers {
        let Ok(resp) = transport
            .call(host_id, &provider.service_id, "mcp.list_tools", json!({}))
            .await
        else {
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
    Ok(catalog)
}

async fn discover_effective_catalog(
    state: &McpSessionState,
    transport: &dyn McpTransport,
) -> (ProviderCatalog, bool, Option<ActiveAgentResp>) {
    match &state.binding {
        BindingMode::Pinned { host_id, .. } => {
            let catalog = discover_live_providers(*host_id, transport)
                .await
                .unwrap_or_default();
            if let Some(path) = &state.cache_path {
                save_catalog_cache(path, &catalog);
            }
            (catalog, true, None)
        }
        BindingMode::Dynamic {
            host_id,
            cwd,
            shared,
        } => {
            let active = resolve_dynamic_agent(state, cwd.as_deref(), None, transport)
                .await
                .ok();
            if active.as_ref().is_some_and(agent_is_active) {
                let catalog = discover_live_providers(*host_id, transport)
                    .await
                    .unwrap_or_default();
                if let Some(path) = &state.cache_path {
                    save_catalog_cache(path, &catalog);
                }
                return (catalog, true, active);
            }
            if *shared
                && let Some(path) = &state.cache_path
                && let Some(cached) = load_catalog_cache(path)
            {
                return (cached, false, active);
            }
            (ProviderCatalog::default(), false, active)
        }
    }
}

async fn resolve_call_context(
    state: &McpSessionState,
    arguments: &Value,
    transport: &dyn McpTransport,
) -> Result<(Option<Uuid>, Uuid, Option<Uuid>)> {
    match &state.binding {
        BindingMode::Pinned {
            host_id,
            workspace_id,
            pane_id,
        } => Ok((*host_id, *workspace_id, *pane_id)),
        BindingMode::Dynamic { host_id, cwd, .. } => {
            let hint = extract_relative_path_hint(arguments);
            let resolved =
                resolve_dynamic_agent(state, cwd.as_deref(), hint.as_deref(), transport).await;

            if let Some(explicit_ws) = arguments
                .get("workspace_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
            {
                let pane_id = resolved
                    .ok()
                    .filter(|resp| resp.workspace_id == Some(explicit_ws))
                    .and_then(|resp| resp.pane_id);
                return Ok((*host_id, explicit_ws, pane_id));
            }

            let Ok(resp) = resolved else {
                bail!("corvid MCP tools are only active inside a Corvid workspace");
            };
            if let Some(ws) = resp.workspace_id {
                return Ok((*host_id, ws, resp.pane_id));
            }
            if resp.live_agent_count.unwrap_or(0) > 1 {
                bail!(
                    "multiple Corvid workspaces have active agents; focus the target workspace in Corvid or pass workspace_id explicitly"
                );
            }
            bail!("corvid MCP tools are only active inside a Corvid workspace")
        }
    }
}

fn json_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

async fn handle_mcp_message_async(
    msg: &Value,
    state: &mut McpSessionState,
    transport: &dyn McpTransport,
) -> Vec<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);

    if method.is_none() {
        if let Some(req_id) = id.as_ref().and_then(json_id_key)
            && state.pending_roots_req_ids.remove(&req_id)
            && let Some(roots) = msg
                .get("result")
                .and_then(|r| r.get("roots"))
                .and_then(Value::as_array)
        {
            state.roots = roots
                .iter()
                .filter_map(|entry| entry.get("uri").and_then(Value::as_str))
                .filter_map(file_uri_to_path)
                .collect();
            let (catalog, _, _) = discover_effective_catalog(state, transport).await;
            let fp = catalog_fingerprint(&catalog);
            let changed = state.last_fingerprint.as_ref() != Some(&fp);
            state.catalog = catalog;
            state.last_fingerprint = Some(fp);
            if changed && state.initialized {
                return vec![json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed"
                })];
            }
        }
        return Vec::new();
    }

    let method = method.unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" {
        state.initialized = true;
        if state.client_supports_roots {
            return vec![state.alloc_roots_list_request()];
        }
        return Vec::new();
    }
    if method == "notifications/roots/list_changed" {
        if state.client_supports_roots {
            return vec![state.alloc_roots_list_request()];
        }
        return Vec::new();
    }
    let Some(req_id) = id else {
        return Vec::new();
    };

    let result = match method {
        "initialize" => {
            if let Some(name) = params
                .get("clientInfo")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                state.client_name = Some(name.to_owned());
            }
            state.client_supports_roots = params
                .get("capabilities")
                .and_then(|c| c.get("roots"))
                .is_some_and(|r| !r.is_null());

            let (catalog, _, _) = discover_effective_catalog(state, transport).await;
            let fp = catalog_fingerprint(&catalog);
            state.catalog = catalog;
            state.last_fingerprint = Some(fp);

            let mut init = json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": {
                    "name": "corvid",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            if let Some(instructions) = &state.catalog.instructions
                && let Some(obj) = init.as_object_mut()
            {
                obj.insert("instructions".to_owned(), json!(instructions));
            }
            Ok(init)
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let (catalog, _, _) = discover_effective_catalog(state, transport).await;
            let fp = catalog_fingerprint(&catalog);
            state.catalog = catalog;
            state.last_fingerprint = Some(fp);
            Ok(json!({ "tools": state.catalog.tools }))
        }
        "tools/call" => {
            let tool = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match resolve_call_context(state, &arguments, transport).await {
                Err(err) => Err(err),
                Ok((host_id, workspace_id, pane_id)) => {
                    if !state.catalog.tool_routes.contains_key(tool)
                        && let Ok(live) = discover_live_providers(host_id, transport).await
                    {
                        if let Some(path) = &state.cache_path {
                            save_catalog_cache(path, &live);
                        }
                        state.last_fingerprint = Some(catalog_fingerprint(&live));
                        state.catalog = live;
                    }
                    match state.catalog.tool_routes.get(tool) {
                        Some(service_id) => transport
                            .call(
                                host_id,
                                service_id,
                                "mcp.call_tool",
                                json!({
                                    "name": tool,
                                    "arguments": arguments,
                                    "context": {
                                        "host_id": host_id,
                                        "workspace_id": workspace_id,
                                        "pane_id": pane_id,
                                    }
                                }),
                            )
                            .await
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
        }
        other => Err(anyhow::anyhow!("unknown JSON-RPC method '{other}'")),
    };

    let response = match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32000, "message": err.to_string() }
        }),
    };
    vec![response]
}

fn write_json_messages(writer: &mut impl Write, messages: &[Value]) -> Result<()> {
    for msg in messages {
        serde_json::to_writer(&mut *writer, msg)?;
        writeln!(writer)?;
    }
    writer.flush()?;
    Ok(())
}

async fn check_catalog_changed(
    state: &mut McpSessionState,
    transport: &dyn McpTransport,
) -> Option<Value> {
    if !state.initialized {
        return None;
    }
    let (catalog, _, _) = discover_effective_catalog(state, transport).await;
    let fp = catalog_fingerprint(&catalog);
    if state.last_fingerprint.as_ref() == Some(&fp) {
        return None;
    }
    state.catalog = catalog;
    state.last_fingerprint = Some(fp);
    Some(json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed"
    }))
}

fn serve_mcp_stdio_async(
    mut writer: impl Write,
    state: &mut McpSessionState,
    transport: &dyn McpTransport,
) -> Result<()> {
    let (line_tx, mut line_rx) = corvid_async::mpsc::channel::<io::Result<String>>(64);
    let _reader_thread = std::thread::Builder::new()
        .name("corvid-mcp-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin().lock();
            for line in stdin.lines() {
                if line_tx.send_blocking(line).is_err() {
                    break;
                }
            }
        })
        .context("spawning MCP stdin reader thread")?;

    corvid_async::task::block_on(async {
        let mut watch = corvid_async::time::interval(CATALOG_WATCH_INTERVAL);
        watch.set_missed_tick_behavior(corvid_async::time::MissedTickBehavior::Delay);
        let _ = watch.tick().await;

        loop {
            corvid_async::select! {
                incoming = line_rx.recv() => {
                    let Some(line_res) = incoming else {
                        break;
                    };
                    let line = line_res?;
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
                            write_json_messages(&mut writer, &[err_resp])?;
                            continue;
                        }
                    };
                    let outgoing = handle_mcp_message_async(&parsed, state, transport).await;
                    if !outgoing.is_empty() {
                        write_json_messages(&mut writer, &outgoing)?;
                    }
                }
                _ = watch.tick() => {
                    if let Some(notification) = check_catalog_changed(state, transport).await {
                        write_json_messages(&mut writer, &[notification])?;
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    })??;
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

fn build_install_command(
    agent: McpAgent,
    exe_path: &Path,
    shared: bool,
) -> (&'static str, Vec<String>) {
    let exe = exe_path.to_string_lossy().into_owned();
    let mut mcp_args = vec![exe, "mcp".to_owned()];
    if shared {
        mcp_args.push("--shared".to_owned());
    }
    match agent {
        McpAgent::Claude => {
            let mut args = vec![
                "mcp".into(),
                "add".into(),
                "--scope".into(),
                "user".into(),
                "corvid".into(),
                "--".into(),
            ];
            args.extend(mcp_args);
            ("claude", args)
        }
        McpAgent::Codex => {
            let mut args = vec!["mcp".into(), "add".into(), "corvid".into(), "--".into()];
            args.extend(mcp_args);
            ("codex", args)
        }
        McpAgent::Agy => {
            let mut args = vec!["mcp".into(), "add".into(), "corvid".into(), "--".into()];
            args.extend(mcp_args);
            ("agy", args)
        }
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
    shared: bool,
    home: Option<&Path>,
    mut runner: impl FnMut(&str, &[String]) -> Result<AgentCliOutcome>,
) -> Result<String> {
    let (program, install_args) = build_install_command(agent, exe_path, shared);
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
    let shared = options.shared || env_bool("CORVID_MCP_SHARED");
    let binding = build_initial_binding(
        options.host_id,
        options.workspace_id,
        env_uuid("CORVID_HOST_ID"),
        env_uuid("CORVID_WORKSPACE_ID"),
        env_uuid("CORVID_PANE_ID"),
        cwd,
        shared,
    );
    let mut state = McpSessionState::new(binding, default_catalog_cache_path());

    match options.command.unwrap_or(McpCommand::Serve) {
        McpCommand::Serve => {
            let stdout = io::stdout().lock();
            serve_mcp_stdio_async(stdout, &mut state, &transport)?;
        }
        McpCommand::Status => {
            let exe = current_corvid_executable()?;
            let (catalog, live, active) =
                corvid_async::task::block_on(discover_effective_catalog(&state, &transport))?;
            let tool_names: Vec<&str> = catalog
                .tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect();
            println!("Executable: {}", exe.display());
            println!("Runtime dir: {}", runtime_dir.display());
            match &state.binding {
                BindingMode::Pinned {
                    host_id, pane_id, ..
                } => {
                    let host_label = if host_id.is_some() { "remote" } else { "local" };
                    let pane_label = if pane_id.is_some() { "set" } else { "none" };
                    println!("Context: pinned (host={host_label}, pane={pane_label})");
                }
                BindingMode::Dynamic {
                    host_id, shared, ..
                } => {
                    let host_label = if host_id.is_some() { "remote" } else { "local" };
                    let live_count = active
                        .as_ref()
                        .and_then(|a| a.live_agent_count)
                        .unwrap_or(0);
                    let target_label = if active.as_ref().and_then(|a| a.workspace_id).is_some() {
                        "resolved"
                    } else if live_count > 1 {
                        "ambiguous (awaiting focus/roots)"
                    } else {
                        "inactive outside Corvid"
                    };
                    let source_label = if live {
                        "live"
                    } else if *shared && !catalog.tools.is_empty() {
                        "cached"
                    } else {
                        "none"
                    };
                    println!(
                        "Context: dynamic (host={host_label}, shared={shared}, live_agents={live_count}, target={target_label}, catalog={source_label})"
                    );
                }
            }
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
            println!("\nLong-lived shared MCP servers (add \"--shared\" to args):");
            println!("  [\"{exe_str}\", \"mcp\", \"--shared\"]");
            println!("\nCodex CLI:");
            println!("  codex mcp add corvid -- \"{exe_str}\" mcp");
        }
        McpCommand::Install {
            agent,
            no_skill,
            shared,
        } => {
            let exe = current_corvid_executable()?;
            let home = user_home_dir().ok();
            let message = install_with_runner(
                agent,
                &exe,
                no_skill,
                shared,
                home.as_deref(),
                run_agent_cli,
            )?;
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
        providers: RefCell<Vec<Value>>,
        tools_by_service: RefCell<HashMap<String, Value>>,
        active_agent: RefCell<ActiveAgentResp>,
        daemon_online: RefCell<bool>,
        calls: RefCell<Vec<CallRecord>>,
    }

    impl MockTransport {
        fn new(
            providers: Vec<Value>,
            tools_by_service: HashMap<String, Value>,
            active_agent: Option<(Uuid, Uuid)>,
        ) -> Self {
            let active = match active_agent {
                Some((ws, pane)) => ActiveAgentResp {
                    workspace_id: Some(ws),
                    pane_id: Some(pane),
                    live_agent_count: Some(1),
                },
                None => ActiveAgentResp {
                    workspace_id: None,
                    pane_id: None,
                    live_agent_count: Some(0),
                },
            };
            Self {
                providers: RefCell::new(providers),
                tools_by_service: RefCell::new(tools_by_service),
                active_agent: RefCell::new(active),
                daemon_online: RefCell::new(true),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl McpTransport for MockTransport {
        fn call<'a>(
            &'a self,
            host_id: Option<Uuid>,
            service_id: &'a str,
            method: &'a str,
            payload: Value,
        ) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async move {
                self.calls.borrow_mut().push((
                    host_id,
                    service_id.to_owned(),
                    method.to_owned(),
                    payload.clone(),
                ));
                if !*self.daemon_online.borrow() {
                    bail!("daemon socket unavailable");
                }
                match (service_id, method) {
                    (CORVID_MCP_SERVICE_ID, "resolve_active_agent") => {
                        let active = self.active_agent.borrow();
                        Ok(json!({
                            "workspace_id": active.workspace_id,
                            "pane_id": active.pane_id,
                            "live_agent_count": active.live_agent_count,
                        }))
                    }
                    (CORVID_MCP_SERVICE_ID, "list_providers") => {
                        Ok(json!({ "providers": self.providers.borrow().clone() }))
                    }
                    (svc, "mcp.list_tools") => self
                        .tools_by_service
                        .borrow()
                        .get(svc)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("missing service {svc}")),
                    (svc, "mcp.call_tool") => Ok(json!({ "routed_to": svc })),
                    _ => bail!("unexpected call {service_id}::{method}"),
                }
            })
        }
    }

    #[test]
    fn outside_corvid_exposes_no_tools_or_instructions() {
        let transport = MockTransport::new(
            vec![json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" })],
            HashMap::new(),
            None,
        );
        let binding =
            build_initial_binding(None, None, None, None, None, Some("/tmp".to_owned()), false);
        let mut state = McpSessionState::new(binding, None);

        corvid_async::task::block_on(async {
            let init = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert!(init["result"].get("instructions").is_none());
            assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);

            let list = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert_eq!(list["result"]["tools"], json!([]));
        })
        .unwrap();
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
        let transport = MockTransport::new(
            vec![
                json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" }),
                json!({ "plugin_id": "community.diagrams", "service_id": "diagram.preview.v1" }),
            ],
            tools_by_service,
            None,
        );
        let binding = build_initial_binding(None, None, None, Some(ws), Some(pane), None, false);
        let mut state = McpSessionState::new(binding, None);

        corvid_async::task::block_on(async {
            let init = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            let instr = init["result"]["instructions"].as_str().unwrap();
            assert!(instr.contains("Guide instructions"));
            assert!(instr.contains("Diagram instructions"));

            let list = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);

            let call = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "render_mermaid",
                        "arguments": { "source": "graph TD; A-->B;" }
                    }
                }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            let text = call["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("diagram.preview.v1"));
            let calls = transport.calls.borrow();
            let last = calls.last().unwrap();
            assert_eq!(last.1, "diagram.preview.v1");
            assert_eq!(last.2, "mcp.call_tool");
            assert_eq!(last.3["context"]["workspace_id"], ws.to_string());
            assert_eq!(last.3["context"]["pane_id"], pane.to_string());
        })
        .unwrap();
    }

    #[test]
    fn dynamic_mode_rebinds_and_emits_list_changed_when_corvid_starts_later() {
        let mut tools_by_service = HashMap::new();
        tools_by_service.insert(
            "code.guide.v1".to_owned(),
            json!({
                "instructions": "Guide instructions",
                "tools": [{ "name": "focus_code" }]
            }),
        );
        let transport = MockTransport::new(
            vec![json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" })],
            tools_by_service,
            None,
        );
        *transport.daemon_online.borrow_mut() = false;

        let binding = build_initial_binding(
            None,
            None,
            None,
            None,
            None,
            Some("/home/user".to_owned()),
            false,
        );
        let mut state = McpSessionState::new(binding, None);

        corvid_async::task::block_on(async {
            let init = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "clientInfo": { "name": "antigravity" },
                        "capabilities": { "roots": { "listChanged": true } }
                    }
                }),
                &mut state,
                &transport,
            )
            .await;
            assert_eq!(init.len(), 1);
            assert_eq!(state.client_name.as_deref(), Some("antigravity"));
            assert!(state.client_supports_roots);

            let initialized = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                &mut state,
                &transport,
            )
            .await;
            assert_eq!(initialized.len(), 1);
            assert_eq!(initialized[0]["method"], "roots/list");
            let roots_req_id = initialized[0]["id"].clone();

            let roots_reply = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": roots_req_id,
                    "result": { "roots": [{ "uri": "file:///work/my%20repo", "name": "my repo" }] }
                }),
                &mut state,
                &transport,
            )
            .await;
            assert!(roots_reply.is_empty());
            assert_eq!(state.roots, vec!["/work/my repo"]);

            // Before Corvid starts, watcher sees no change.
            assert!(check_catalog_changed(&mut state, &transport).await.is_none());

            // Now Corvid starts with an active workspace/agent.
            let ws = Uuid::new_v4();
            let pane = Uuid::new_v4();
            *transport.daemon_online.borrow_mut() = true;
            *transport.active_agent.borrow_mut() = ActiveAgentResp {
                workspace_id: Some(ws),
                pane_id: Some(pane),
                live_agent_count: Some(1),
            };

            let notif = check_catalog_changed(&mut state, &transport)
                .await
                .expect("should emit notifications/tools/list_changed");
            assert_eq!(notif["method"], "notifications/tools/list_changed");

            let list = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert_eq!(list["result"]["tools"][0]["name"], "focus_code");

            let call = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "focus_code",
                        "arguments": {
                            "target": { "relative_path": "src/lib.rs", "start_line": 1, "end_line": 2 }
                        }
                    }
                }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert!(call.get("result").is_some());
            let calls = transport.calls.borrow();
            let resolve_call = calls
                .iter()
                .rev()
                .find(|(_, _, m, _)| m == "resolve_active_agent")
                .unwrap();
            assert_eq!(resolve_call.3["roots"], json!(["/work/my repo"]));
            assert_eq!(resolve_call.3["client_name"], "antigravity");
            assert_eq!(resolve_call.3["relative_path_hint"], "src/lib.rs");
        })
        .unwrap();
    }

    #[test]
    fn shared_mode_serves_cached_tools_offline_and_routes_when_daemon_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("mcp-catalog-cache.json");

        let mut tools_by_service = HashMap::new();
        tools_by_service.insert(
            "code.guide.v1".to_owned(),
            json!({
                "instructions": "Guide instructions",
                "tools": [{ "name": "focus_code" }]
            }),
        );
        let ws = Uuid::new_v4();
        let pane = Uuid::new_v4();
        let transport = MockTransport::new(
            vec![json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" })],
            tools_by_service,
            Some((ws, pane)),
        );

        // First run while daemon is online populates the cache.
        let binding_online = build_initial_binding(None, None, None, None, None, None, true);
        let mut online_state = McpSessionState::new(binding_online, Some(cache_path.clone()));
        corvid_async::task::block_on(async {
            let _ = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
                &mut online_state,
                &transport,
            )
            .await;
        })
        .unwrap();
        assert!(cache_path.exists());

        // Next shared server starts before daemon is online: still exposes cached tools.
        *transport.daemon_online.borrow_mut() = false;
        let binding_shared = build_initial_binding(None, None, None, None, None, None, true);
        let mut shared_state = McpSessionState::new(binding_shared, Some(cache_path));
        corvid_async::task::block_on(async {
            let list = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                &mut shared_state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert_eq!(list["result"]["tools"][0]["name"], "focus_code");

            // Calling while daemon is offline returns a clear error.
            let offline_call = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "focus_code", "arguments": {} }
                }),
                &mut shared_state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert!(offline_call.get("error").is_some());

            // Once daemon starts, call succeeds dynamically.
            *transport.daemon_online.borrow_mut() = true;
            let live_call = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": { "name": "focus_code", "arguments": {} }
                }),
                &mut shared_state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert!(live_call.get("result").is_some());
        })
        .unwrap();
    }

    #[test]
    fn dynamic_mode_exposes_tools_when_multiple_agents_active_and_reports_ambiguity_on_call() {
        let mut tools_by_service = HashMap::new();
        tools_by_service.insert(
            "code.guide.v1".to_owned(),
            json!({
                "tools": [{ "name": "focus_code" }]
            }),
        );
        let transport = MockTransport::new(
            vec![json!({ "plugin_id": "corvid.code-guide", "service_id": "code.guide.v1" })],
            tools_by_service,
            None,
        );
        *transport.active_agent.borrow_mut() = ActiveAgentResp {
            workspace_id: None,
            pane_id: None,
            live_agent_count: Some(2),
        };
        let binding = build_initial_binding(None, None, None, None, None, None, false);
        let mut state = McpSessionState::new(binding, None);

        corvid_async::task::block_on(async {
            let list = handle_mcp_message_async(
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            assert_eq!(list["result"]["tools"][0]["name"], "focus_code");

            let call = handle_mcp_message_async(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "focus_code", "arguments": {} }
                }),
                &mut state,
                &transport,
            )
            .await
            .pop()
            .unwrap();
            let err_msg = call["error"]["message"].as_str().unwrap();
            assert!(err_msg.contains("multiple Corvid workspaces"));
        })
        .unwrap();
    }

    #[test]
    fn builds_additive_agent_commands_and_installs_skill_files() {
        let exe = Path::new("/Applications/Corvid.app/Contents/MacOS/corvid");
        let (prog, args) = build_install_command(McpAgent::Claude, exe, false);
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
        let (agy_prog, agy_args) = build_install_command(McpAgent::Agy, exe, true);
        assert_eq!(agy_prog, "agy");
        assert_eq!(
            agy_args,
            vec![
                "mcp",
                "add",
                "corvid",
                "--",
                "/Applications/Corvid.app/Contents/MacOS/corvid",
                "mcp",
                "--shared",
            ]
        );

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
