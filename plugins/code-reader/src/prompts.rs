use corvid_code_guide::{ReadingRequest, ReadingScope};

pub const PRESET_PROMPTS: &[(&str, &str)] = &[
    (
        "Explain architecture",
        "Map the entry point, core state machine, key invariants, and tests in logical reading order.",
    ),
    (
        "Trace data flow",
        "Trace the end-to-end data flow step by step, pointing to exact lines and edge cases.",
    ),
    (
        "Review diff risks",
        "Walk through the diff in comprehension order, highlighting behavioral changes, risks, and missing tests.",
    ),
    (
        "Find edge cases",
        "Walk through error handling, boundary checks, and concurrency paths worth double-checking.",
    ),
];

/// Builds a concise, pointer-only instruction for the user's interactive coding agent.
/// The agent stays unmodified in its own terminal pane and drives `corvid-guide` tools.
pub fn build_guided_reading_prompt(request: &ReadingRequest) -> String {
    let scope_desc = match &request.scope {
        ReadingScope::Files { paths } => {
            if paths.is_empty() {
                "the workspace files you identify as relevant".to_owned()
            } else {
                format!("files: {}", paths.join(", "))
            }
        }
        ReadingScope::Topic { query } => format!("topic: {query}"),
        ReadingScope::GitDiff { base_ref, head_ref } => match (base_ref, head_ref) {
            (Some(b), Some(h)) => format!("git diff {b}..{h}"),
            (Some(b), None) => format!("git diff against {b}"),
            _ => "working tree git diff".to_owned(),
        },
        ReadingScope::PullRequest { number, title } => match title {
            Some(t) => format!("PR #{number}: {t}"),
            None => format!("PR #{number}"),
        },
    };
    format!(
        "Start a guided code reading session in Corvid Code Reader for workspace {ws}.\n\
         Scope: {scope_desc}\n\
         Goal: {instruction}\n\n\
         Use the corvid-guide MCP/CLI tools (`get_reading_request`, `create_walkthrough`, `upsert_step`, `focus_code`, `get_reader_context`, `list_user_questions`, `resolve_user_question`).\n\
         Always pass pointer-only references (`relative_path`, `start_line`, `end_line`, `anchor_text`) and never copy raw source dumps into walkthrough markdown.",
        ws = request.workspace_id,
        instruction = request.instruction.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn builds_pointer_only_guided_reading_prompt() {
        let req = ReadingRequest {
            workspace_id: Uuid::nil(),
            scope: ReadingScope::Topic {
                query: "OSC 7577 resume".into(),
            },
            instruction: "Explain token auth and restore flow.".into(),
            provider_id: Some("claude".into()),
            agent_pane_id: None,
            updated_unix_ms: 1,
        };
        let prompt = build_guided_reading_prompt(&req);
        assert!(prompt.contains("OSC 7577 resume"));
        assert!(prompt.contains("create_walkthrough"));
        assert!(prompt.contains("anchor_text"));
        assert!(prompt.contains("pointer-only"));
    }
}
