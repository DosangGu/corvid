use serde_json::{Value, json};
use uuid::Uuid;

pub const CODE_GUIDE_MCP_INSTRUCTIONS: &str = "Use Corvid Code Reader to visually highlight code you are explaining or reviewing to the user. Do NOT call focus_code during routine file exploration; call focus_code or create_walkthrough only when walking the user through code or pointing out specific review findings.";

pub fn mcp_tools_list() -> Value {
    json!({
        "tools": [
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
            "create_walkthrough" | "focus_code" | "get_reader_context"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_tools_list_exposes_expected_tools_and_injects_context() {
        let list = mcp_tools_list();
        let names: Vec<&str> = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "create_walkthrough",
                "upsert_step",
                "focus_code",
                "get_reader_context",
            ]
        );

        let ws = Uuid::new_v4();
        let pane = Uuid::new_v4();
        let injected = inject_tool_context(
            "focus_code",
            json!({ "target": { "relative_path": "src/lib.rs", "start_line": 1, "end_line": 2 } }),
            Some(ws),
            Some(pane),
        );
        assert_eq!(injected["workspace_id"], ws.to_string());
        assert_eq!(injected["source_pane_id"], pane.to_string());
    }
}
