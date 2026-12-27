use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use corvid_client::ControlEndpoint;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::protocol::CODE_GUIDE_SERVICE_ID;

pub const CODE_GUIDE_MCP_INSTRUCTIONS: &str = "Use Corvid Code Reader to visually highlight code you are explaining or reviewing to the user. Do NOT call focus_code during routine file exploration; call focus_code or create_walkthrough only when walking the user through code or pointing out specific review findings.";

#[derive(Clone, Debug)]
pub struct GuideContext {
    pub host_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub pane_id: Option<Uuid>,
    pub runtime_dir: PathBuf,
}

impl GuideContext {
    pub fn from_env_and_overrides(
        host_id: Option<Uuid>,
        workspace_id: Option<Uuid>,
        runtime_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let env_uuid = |key: &str| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .and_then(|v| Uuid::parse_str(&v).ok())
        };
        let resolved_runtime = match runtime_dir {
            Some(dir) => dir,
            None => corvid_protocol::paths::daemon_runtime(None)
                .context("resolving Corvid daemon runtime directory")?
                .path()
                .to_path_buf(),
        };
        Ok(Self {
            host_id: host_id.or_else(|| env_uuid("CORVID_HOST_ID")),
            workspace_id: workspace_id.or_else(|| env_uuid("CORVID_WORKSPACE_ID")),
            pane_id: env_uuid("CORVID_PANE_ID"),
            runtime_dir: resolved_runtime,
        })
    }
}

pub trait GuideTransport {
    fn call(&self, method: &str, payload: Value) -> Result<Value>;
}

pub struct ControlGuideTransport {
    ctx: GuideContext,
}

impl ControlGuideTransport {
    pub fn new(ctx: GuideContext) -> Self {
        Self { ctx }
    }
}

impl GuideTransport for ControlGuideTransport {
    fn call(&self, method: &str, payload: Value) -> Result<Value> {
        let payload_json = serde_json::to_vec(&payload)?;
        let endpoint = ControlEndpoint::Local(self.ctx.runtime_dir.clone());
        let host_id = self.ctx.host_id;
        let method = method.to_owned();
        let resp = corvid_async::task::block_on(async move {
            endpoint
                .call_remote_service(
                    Some("corvid.guide-cli"),
                    host_id,
                    CODE_GUIDE_SERVICE_ID,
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

pub fn mcp_tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "get_reading_request",
                "description": "Read the user's active reading request (scope & instruction) for the current workspace.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "workspace_id": { "type": "string" } }
                }
            },
            {
                "name": "create_walkthrough",
                "description": "Create a multi-step guided walkthrough session containing pointer-only steps (never copy raw source code). Auto-opens Corvid's side-by-side Code Reader pane; for single-location highlights call focus_code directly.",
                "inputSchema": {
                    "type": "object",
                    "required": ["title", "scope"],
                    "properties": {
                        "workspace_id": { "type": "string" },
                        "source_pane_id": { "type": "string" },
                        "title": { "type": "string" },
                        "scope": { "type": "object" },
                        "summary": { "type": "string" },
                        "steps": { "type": "array" }
                    }
                }
            },
            {
                "name": "upsert_step",
                "description": "Add or update a single walkthrough step incrementally.",
                "inputSchema": {
                    "type": "object",
                    "required": ["session_id", "step"],
                    "properties": {
                        "session_id": { "type": "string" },
                        "step": { "type": "object" }
                    }
                }
            },
            {
                "name": "focus_code",
                "description": "Highlight a file and line range in Corvid Code Reader (with optional anchor_text verification). Can be called standalone without session_id to open or update the side-by-side Code Reader pane next to your terminal.",
                "inputSchema": {
                    "type": "object",
                    "required": ["target"],
                    "properties": {
                        "session_id": { "type": "string" },
                        "workspace_id": { "type": "string" },
                        "source_pane_id": { "type": "string" },
                        "step_id": { "type": "string" },
                        "target": { "type": "object" },
                        "explanation": { "type": "string" },
                        "dim_surrounding": { "type": "boolean" }
                    }
                }
            },
            {
                "name": "get_reader_context",
                "description": "Read what file/line/step the user is currently looking at in Corvid Code Reader.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "workspace_id": { "type": "string" } }
                }
            },
            {
                "name": "list_user_questions",
                "description": "List line-anchored question pins submitted by the user in the Code Reader.",
                "inputSchema": {
                    "type": "object",
                    "required": ["session_id"],
                    "properties": { "session_id": { "type": "string" } }
                }
            },
            {
                "name": "resolve_user_question",
                "description": "Mark a user question pin as resolved with an optional answer summary.",
                "inputSchema": {
                    "type": "object",
                    "required": ["session_id", "question_id"],
                    "properties": {
                        "session_id": { "type": "string" },
                        "question_id": { "type": "string" },
                        "answer": { "type": "string" }
                    }
                }
            }
        ]
    })
}

pub fn inject_tool_context(
    tool: &str,
    mut args: Value,
    default_workspace: Option<Uuid>,
    default_pane: Option<Uuid>,
) -> Value {
    if let Some(obj) = args.as_object_mut() {
        if matches!(
            tool,
            "get_reading_request" | "create_walkthrough" | "focus_code" | "get_reader_context"
        ) && !obj.contains_key("workspace_id")
            && let Some(ws) = default_workspace
        {
            obj.insert("workspace_id".to_owned(), json!(ws.to_string()));
        }
        if matches!(tool, "create_walkthrough" | "focus_code")
            && !obj.contains_key("source_pane_id")
            && let Some(pane) = default_pane
        {
            obj.insert("source_pane_id".to_owned(), json!(pane.to_string()));
        }
    }
    args
}

pub fn handle_mcp_message(
    msg: &Value,
    default_workspace: Option<Uuid>,
    default_pane: Option<Uuid>,
    transport: &dyn GuideTransport,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" || id.is_none() {
        return None;
    }
    let req_id = id.expect("checked Some above");

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "instructions": CODE_GUIDE_MCP_INSTRUCTIONS,
            "serverInfo": {
                "name": "corvid-guide",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(mcp_tools_list()),
        "tools/call" => {
            let tool = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let raw_args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args = inject_tool_context(tool, raw_args, default_workspace, default_pane);
            match tool {
                "get_reading_request"
                | "create_walkthrough"
                | "upsert_step"
                | "focus_code"
                | "get_reader_context"
                | "list_user_questions"
                | "resolve_user_question" => transport.call(tool, args).map(|value| {
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&value).unwrap_or_default()
                        }]
                    })
                }),
                other => Err(anyhow::anyhow!("unknown MCP tool '{other}'")),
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

pub fn serve_mcp_stdio(
    reader: impl BufRead,
    mut writer: impl Write,
    default_workspace: Option<Uuid>,
    default_pane: Option<Uuid>,
    transport: &dyn GuideTransport,
) -> Result<()> {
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
        if let Some(resp) = handle_mcp_message(&parsed, default_workspace, default_pane, transport)
        {
            serde_json::to_writer(&mut writer, &resp)?;
            writeln!(writer)?;
            writer.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockTransport(RefCell<Vec<(String, Value)>>);
    impl GuideTransport for MockTransport {
        fn call(&self, method: &str, payload: Value) -> Result<Value> {
            self.0.borrow_mut().push((method.to_owned(), payload));
            Ok(json!({ "ok": true, "method": method }))
        }
    }

    #[test]
    fn mcp_stdio_serves_initialize_tools_list_and_tools_call_with_env_workspace() {
        let ws = Uuid::new_v4();
        let pane = Uuid::new_v4();
        let transport = MockTransport(RefCell::new(Vec::new()));
        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_reading_request","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"focus_code","arguments":{"target":{"relative_path":"src/lib.rs","start_line":10,"end_line":20},"explanation":"Entry"}}}),
        );
        let mut out = Vec::new();
        serve_mcp_stdio(input.as_bytes(), &mut out, Some(ws), Some(pane), &transport).unwrap();
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "corvid-guide");
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 7);
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[3]["id"], 4);
        let calls = transport.0.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "get_reading_request");
        assert_eq!(calls[0].1["workspace_id"], ws.to_string());
        assert_eq!(calls[1].0, "focus_code");
        assert_eq!(calls[1].1["workspace_id"], ws.to_string());
        assert_eq!(calls[1].1["source_pane_id"], pane.to_string());
    }
}
