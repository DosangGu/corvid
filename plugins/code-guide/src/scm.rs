use std::process::Command;
use std::time::Duration;

use anyhow::Result;
use corvid_plugin_sdk::{HostClient, ServiceCall};
use corvid_protocol::subprocess::{RunError, RunOptions, run_bounded};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const SCM_PR_SERVICE_ID: &str = "scm.pr.v1";

pub const MAX_PR_LIST: usize = 30;
pub const MAX_PR_NUMBER: u64 = 999_999_999;
pub const MAX_PR_OUTPUT_BYTES: usize = 128 * 1024;
pub const MAX_PR_COMMENT_BYTES: usize = 16 * 1024;
pub const GH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_GH_STDERR_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiRollupStatus {
    Pass,
    Fail,
    Pending,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestSummary {
    pub number: u64,
    pub title: String,
    pub author: String,
    pub head_ref: String,
    pub base_ref: String,
    pub state: String,
    pub is_draft: bool,
    pub ci_status: CiRollupStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckItem {
    pub name: String,
    pub status: String,
    pub conclusion: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestDetail {
    pub summary: PullRequestSummary,
    pub body: String,
    pub files: Vec<String>,
    pub checks: Vec<PrCheckItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrListQuery {
    pub workspace_id: Uuid,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrNumberQuery {
    pub workspace_id: Uuid,
    pub number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrListResponse {
    pub pull_requests: Vec<PullRequestSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDiffResponse {
    pub number: u64,
    pub diff: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrChecksResponse {
    pub number: u64,
    pub rollup: CiRollupStatus,
    pub checks: Vec<PrCheckItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostPrCommentPayload {
    pub workspace_id: Uuid,
    pub number: u64,
    pub body: String,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostPrCommentResponse {
    pub number: u64,
    pub posted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScmCapabilitiesResponse {
    pub read_only: bool,
    pub can_post_pr_comment: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScmError {
    code: &'static str,
    message: String,
}

impl ScmError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: sanitize_text(&message.into()),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

pub struct PrCommandOutput {
    pub stdout: Vec<u8>,
    pub truncated: bool,
}

pub trait PrCommandRunner {
    fn run_gh(
        &self,
        workspace_id: Uuid,
        args: &[String],
        max_bytes: usize,
    ) -> Result<PrCommandOutput, ScmError>;
}

/// Executes strictly allowlisted, shell-free `gh` invocations using the host's
/// existing `gh` authentication session without exposing auth tokens to plugins.
pub struct HostGhRunner;

impl PrCommandRunner for HostGhRunner {
    fn run_gh(
        &self,
        _workspace_id: Uuid,
        args: &[String],
        max_bytes: usize,
    ) -> Result<PrCommandOutput, ScmError> {
        let mut cmd = Command::new("gh");
        cmd.args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1");
        let out = run_bounded(
            cmd,
            RunOptions {
                stdin: None,
                max_stdout: Some(max_bytes.saturating_add(1)),
                max_stderr: Some(MAX_GH_STDERR_BYTES),
                timeout: GH_TIMEOUT,
                poll_interval: Duration::from_millis(10),
            },
        )
        .map_err(|err| match err {
            RunError::Spawn(io_err) => {
                ScmError::new("Unavailable", format!("failed to launch gh: {io_err}"))
            }
            RunError::TimedOut => ScmError::new("Timeout", "gh command timed out"),
            RunError::Wait(io_err) => {
                ScmError::new("Internal", format!("failed waiting for gh: {io_err}"))
            }
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr.trim();
            let msg = if detail.is_empty() {
                format!("gh exited with status {}", out.status)
            } else {
                format!("gh failed: {}", truncate_chars(detail, 240))
            };
            return Err(ScmError::new("CommandFailed", msg));
        }
        let mut stdout = out.stdout;
        let truncated = stdout.len() > max_bytes;
        if truncated {
            stdout.truncate(max_bytes);
        }
        Ok(PrCommandOutput { stdout, truncated })
    }
}

#[derive(Default)]
pub struct ScmPrService {
    pr_comment_enabled: bool,
}

impl ScmPrService {
    pub fn with_pr_comment_enabled(enabled: bool) -> Self {
        Self {
            pr_comment_enabled: enabled,
        }
    }

    pub fn capabilities(&self) -> ScmCapabilitiesResponse {
        ScmCapabilitiesResponse {
            read_only: !self.pr_comment_enabled,
            can_post_pr_comment: self.pr_comment_enabled,
        }
    }

    pub fn list_prs(
        &self,
        query: &PrListQuery,
        runner: &dyn PrCommandRunner,
    ) -> Result<PrListResponse, ScmError> {
        let state = validate_pr_state(query.state.as_deref())?;
        let limit = query
            .limit
            .unwrap_or(MAX_PR_LIST as u32)
            .clamp(1, MAX_PR_LIST as u32);
        let args = vec![
            "pr".to_owned(),
            "list".to_owned(),
            "--state".to_owned(),
            state.to_owned(),
            "--limit".to_owned(),
            limit.to_string(),
            "--json".to_owned(),
            "number,title,author,headRefName,baseRefName,state,isDraft,statusCheckRollup"
                .to_owned(),
        ];
        let output = runner.run_gh(query.workspace_id, &args, MAX_PR_OUTPUT_BYTES)?;
        let pull_requests = parse_pr_list_json(&output.stdout)?;
        Ok(PrListResponse { pull_requests })
    }

    pub fn get_pr(
        &self,
        query: &PrNumberQuery,
        runner: &dyn PrCommandRunner,
    ) -> Result<PullRequestDetail, ScmError> {
        let number = validate_pr_number(query.number)?;
        let args = vec![
            "pr".to_owned(),
            "view".to_owned(),
            number.to_string(),
            "--json".to_owned(),
            "number,title,author,headRefName,baseRefName,state,isDraft,body,files,statusCheckRollup"
                .to_owned(),
        ];
        let output = runner.run_gh(query.workspace_id, &args, MAX_PR_OUTPUT_BYTES)?;
        parse_pr_detail_json(&output.stdout)
    }

    pub fn get_pr_diff(
        &self,
        query: &PrNumberQuery,
        runner: &dyn PrCommandRunner,
    ) -> Result<PrDiffResponse, ScmError> {
        let number = validate_pr_number(query.number)?;
        let args = vec!["pr".to_owned(), "diff".to_owned(), number.to_string()];
        let output = runner.run_gh(query.workspace_id, &args, MAX_PR_OUTPUT_BYTES)?;
        Ok(PrDiffResponse {
            number,
            diff: String::from_utf8_lossy(&output.stdout).into_owned(),
            truncated: output.truncated,
        })
    }

    pub fn get_pr_checks(
        &self,
        query: &PrNumberQuery,
        runner: &dyn PrCommandRunner,
    ) -> Result<PrChecksResponse, ScmError> {
        let number = validate_pr_number(query.number)?;
        let args = vec![
            "pr".to_owned(),
            "checks".to_owned(),
            number.to_string(),
            "--json".to_owned(),
            "name,state,bucket,link".to_owned(),
        ];
        let output = runner.run_gh(query.workspace_id, &args, MAX_PR_OUTPUT_BYTES)?;
        let checks = parse_pr_checks_json(&output.stdout)?;
        let rollup = rollup_ci_status(&checks);
        Ok(PrChecksResponse {
            number,
            rollup,
            checks,
        })
    }

    pub fn post_pr_comment(
        &self,
        payload: &PostPrCommentPayload,
        runner: &dyn PrCommandRunner,
    ) -> Result<PostPrCommentResponse, ScmError> {
        if !self.pr_comment_enabled {
            return Err(ScmError::new(
                "PermissionDenied",
                "opt-in write.pr_comment permission is not granted",
            ));
        }
        if !payload.confirmed {
            return Err(ScmError::new(
                "ConfirmationRequired",
                "posting a PR comment requires explicit user confirmation",
            ));
        }
        let number = validate_pr_number(payload.number)?;
        let body = validate_comment_body(&payload.body)?;
        let args = vec![
            "pr".to_owned(),
            "comment".to_owned(),
            number.to_string(),
            "--body".to_owned(),
            body.to_owned(),
        ];
        let _ = runner.run_gh(payload.workspace_id, &args, MAX_PR_OUTPUT_BYTES)?;
        Ok(PostPrCommentResponse {
            number,
            posted: true,
        })
    }
}

pub fn handle_scm_service_call(
    client: &HostClient,
    scm: &ScmPrService,
    runner: &dyn PrCommandRunner,
    call: &ServiceCall,
) -> Result<()> {
    match call.method.as_str() {
        "get_capabilities" => respond_json(client, &call.call_id, &scm.capabilities()),
        "list_prs" => {
            let Some(query) = parse_arg::<PrListQuery>(client, call)? else {
                return Ok(());
            };
            respond_scm_result(client, &call.call_id, scm.list_prs(&query, runner))
        }
        "get_pr" => {
            let Some(query) = parse_arg::<PrNumberQuery>(client, call)? else {
                return Ok(());
            };
            respond_scm_result(client, &call.call_id, scm.get_pr(&query, runner))
        }
        "get_pr_diff" => {
            let Some(query) = parse_arg::<PrNumberQuery>(client, call)? else {
                return Ok(());
            };
            respond_scm_result(client, &call.call_id, scm.get_pr_diff(&query, runner))
        }
        "get_pr_checks" => {
            let Some(query) = parse_arg::<PrNumberQuery>(client, call)? else {
                return Ok(());
            };
            respond_scm_result(client, &call.call_id, scm.get_pr_checks(&query, runner))
        }
        "post_pr_comment" => {
            let Some(payload) = parse_arg::<PostPrCommentPayload>(client, call)? else {
                return Ok(());
            };
            respond_scm_result(client, &call.call_id, scm.post_pr_comment(&payload, runner))
        }
        other => {
            client.respond_service_error(
                &call.call_id,
                "MethodNotFound",
                &format!("unknown method '{other}' on {SCM_PR_SERVICE_ID}"),
            )?;
            Ok(())
        }
    }
}

fn respond_json<T: Serialize + ?Sized>(
    client: &HostClient,
    call_id: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    client.respond_service_call(call_id, &bytes)?;
    Ok(())
}

fn respond_scm_result<T: Serialize>(
    client: &HostClient,
    call_id: &str,
    result: Result<T, ScmError>,
) -> Result<()> {
    match result {
        Ok(value) => respond_json(client, call_id, &value),
        Err(err) => {
            client.respond_service_error(call_id, err.code(), err.message())?;
            Ok(())
        }
    }
}

fn parse_arg<T: serde::de::DeserializeOwned>(
    client: &HostClient,
    call: &ServiceCall,
) -> Result<Option<T>> {
    match serde_json::from_slice::<T>(&call.payload_json) {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            client.respond_service_error(
                &call.call_id,
                "InvalidArgument",
                &format!("invalid payload: {err}"),
            )?;
            Ok(None)
        }
    }
}

pub fn validate_pr_number(number: u64) -> Result<u64, ScmError> {
    if number == 0 || number > MAX_PR_NUMBER {
        return Err(ScmError::new(
            "InvalidArgument",
            "pull request number must be between 1 and 999999999",
        ));
    }
    Ok(number)
}

pub fn validate_pr_state(state: Option<&str>) -> Result<&'static str, ScmError> {
    match state.map(str::trim).unwrap_or("open") {
        "" | "open" => Ok("open"),
        "closed" => Ok("closed"),
        "merged" => Ok("merged"),
        "all" => Ok("all"),
        other => Err(ScmError::new(
            "InvalidArgument",
            format!("unsupported pull request state '{other}'"),
        )),
    }
}

pub fn validate_comment_body(body: &str) -> Result<&str, ScmError> {
    if body.contains('\0') {
        return Err(ScmError::new(
            "InvalidArgument",
            "comment body must not contain NUL bytes",
        ));
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(ScmError::new(
            "InvalidArgument",
            "comment body must not be empty",
        ));
    }
    if trimmed.len() > MAX_PR_COMMENT_BYTES {
        return Err(ScmError::new(
            "InvalidArgument",
            format!("comment body exceeds {MAX_PR_COMMENT_BYTES} byte limit"),
        ));
    }
    Ok(trimmed)
}

pub fn rollup_ci_status(checks: &[PrCheckItem]) -> CiRollupStatus {
    if checks.is_empty() {
        return CiRollupStatus::Unknown;
    }
    let mut saw_pending = false;
    let mut saw_pass = false;
    for check in checks {
        let status = check.status.to_ascii_lowercase();
        let conclusion = check.conclusion.to_ascii_lowercase();
        let outcome = if !conclusion.is_empty() {
            conclusion.as_str()
        } else {
            status.as_str()
        };
        if matches!(
            outcome,
            "fail"
                | "failure"
                | "error"
                | "cancelled"
                | "canceled"
                | "timed_out"
                | "action_required"
                | "startup_failure"
        ) {
            return CiRollupStatus::Fail;
        }
        if matches!(
            status.as_str(),
            "queued" | "in_progress" | "pending" | "waiting" | "requested" | "expected"
        ) || matches!(outcome, "pending" | "queued" | "in_progress" | "waiting")
        {
            saw_pending = true;
            continue;
        }
        if matches!(
            outcome,
            "pass" | "success" | "skipped" | "neutral" | "skipping"
        ) {
            saw_pass = true;
        }
    }
    if saw_pending {
        CiRollupStatus::Pending
    } else if saw_pass {
        CiRollupStatus::Pass
    } else {
        CiRollupStatus::Unknown
    }
}

pub fn parse_pr_list_json(bytes: &[u8]) -> Result<Vec<PullRequestSummary>, ScmError> {
    let raw: Vec<Value> = serde_json::from_slice(bytes)
        .map_err(|err| ScmError::new("ParseError", format!("invalid PR list JSON: {err}")))?;
    let mut items = Vec::with_capacity(raw.len().min(MAX_PR_LIST));
    for entry in raw.into_iter().take(MAX_PR_LIST) {
        if let Some(summary) = parse_pr_summary_value(&entry) {
            items.push(summary);
        }
    }
    Ok(items)
}

pub fn parse_pr_detail_json(bytes: &[u8]) -> Result<PullRequestDetail, ScmError> {
    let raw: Value = serde_json::from_slice(bytes)
        .map_err(|err| ScmError::new("ParseError", format!("invalid PR detail JSON: {err}")))?;
    let summary = parse_pr_summary_value(&raw)
        .ok_or_else(|| ScmError::new("ParseError", "PR detail JSON missing valid number"))?;
    let body = raw
        .get("body")
        .and_then(Value::as_str)
        .map(sanitize_multiline)
        .unwrap_or_default();
    let files = raw
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.get("path")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                        .map(sanitize_text)
                })
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();
    let checks = raw
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .map(|arr| parse_check_values(arr))
        .unwrap_or_default();
    Ok(PullRequestDetail {
        summary,
        body,
        files,
        checks,
    })
}

pub fn parse_pr_checks_json(bytes: &[u8]) -> Result<Vec<PrCheckItem>, ScmError> {
    let raw: Vec<Value> = serde_json::from_slice(bytes)
        .map_err(|err| ScmError::new("ParseError", format!("invalid PR checks JSON: {err}")))?;
    Ok(parse_check_values(&raw))
}

fn parse_pr_summary_value(val: &Value) -> Option<PullRequestSummary> {
    let number = val.get("number").and_then(Value::as_u64)?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .unwrap_or_default();
    let author = val
        .get("author")
        .and_then(|a| {
            a.get("login")
                .and_then(Value::as_str)
                .or_else(|| a.as_str())
        })
        .map(sanitize_text)
        .unwrap_or_default();
    let head_ref = val
        .get("headRefName")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .unwrap_or_default();
    let base_ref = val
        .get("baseRefName")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .unwrap_or_default();
    let state = val
        .get("state")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .unwrap_or_else(|| "OPEN".to_owned());
    let is_draft = val.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    let checks = val
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .map(|arr| parse_check_values(arr))
        .unwrap_or_default();
    let ci_status = rollup_ci_status(&checks);
    Some(PullRequestSummary {
        number,
        title,
        author,
        head_ref,
        base_ref,
        state,
        is_draft,
        ci_status,
    })
}

fn parse_check_values(values: &[Value]) -> Vec<PrCheckItem> {
    values
        .iter()
        .filter_map(|entry| {
            let name = entry
                .get("name")
                .or_else(|| entry.get("context"))
                .and_then(Value::as_str)
                .map(sanitize_text)?;
            let status = entry
                .get("status")
                .or_else(|| entry.get("state"))
                .and_then(Value::as_str)
                .map(sanitize_text)
                .unwrap_or_default();
            let conclusion = entry
                .get("conclusion")
                .or_else(|| entry.get("bucket"))
                .and_then(Value::as_str)
                .map(sanitize_text)
                .unwrap_or_default();
            let details_url = entry
                .get("detailsUrl")
                .or_else(|| entry.get("link"))
                .or_else(|| entry.get("targetUrl"))
                .and_then(Value::as_str)
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
                .map(sanitize_text);
            Some(PrCheckItem {
                name,
                status,
                conclusion,
                details_url,
            })
        })
        .collect()
}

fn sanitize_text(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_multiline(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in input.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockGhRunner {
        calls: RefCell<Vec<Vec<String>>>,
        response: RefCell<Option<PrCommandOutput>>,
    }

    impl MockGhRunner {
        fn with_json(bytes: &[u8]) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                response: RefCell::new(Some(PrCommandOutput {
                    stdout: bytes.to_vec(),
                    truncated: false,
                })),
            }
        }

        fn with_output(stdout: Vec<u8>, truncated: bool) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                response: RefCell::new(Some(PrCommandOutput { stdout, truncated })),
            }
        }
    }

    impl PrCommandRunner for MockGhRunner {
        fn run_gh(
            &self,
            _workspace_id: Uuid,
            args: &[String],
            _max_bytes: usize,
        ) -> Result<PrCommandOutput, ScmError> {
            self.calls.borrow_mut().push(args.to_vec());
            self.response
                .borrow_mut()
                .take()
                .ok_or_else(|| ScmError::new("Internal", "no mock output"))
        }
    }

    #[test]
    fn validates_pr_number_state_and_comment_body() {
        assert!(validate_pr_number(0).is_err());
        assert!(validate_pr_number(MAX_PR_NUMBER + 1).is_err());
        assert_eq!(validate_pr_number(42).unwrap(), 42);

        assert_eq!(validate_pr_state(None).unwrap(), "open");
        assert_eq!(validate_pr_state(Some("merged")).unwrap(), "merged");
        assert!(validate_pr_state(Some("--evil")).is_err());

        assert!(validate_comment_body("   ").is_err());
        assert!(validate_comment_body("hi\0there").is_err());
        let oversized = "a".repeat(MAX_PR_COMMENT_BYTES + 1);
        assert!(validate_comment_body(&oversized).is_err());
        assert_eq!(
            validate_comment_body("  Looks good  ").unwrap(),
            "Looks good"
        );
    }

    #[test]
    fn parses_pr_list_detail_checks_and_computes_ci_rollup() {
        let list_json = br#"[
            {
                "number": 1085,
                "title": "Add\u0007 PR picker",
                "author": { "login": "octocat" },
                "headRefName": "feature/guided-code-reader",
                "baseRefName": "main",
                "state": "OPEN",
                "isDraft": false,
                "statusCheckRollup": [
                    { "name": "fmt", "status": "COMPLETED", "conclusion": "SUCCESS" },
                    { "name": "clippy", "status": "IN_PROGRESS", "conclusion": "" }
                ]
            },
            {
                "number": 1086,
                "title": "Failing check PR",
                "author": { "login": "dev" },
                "headRefName": "fix/oops",
                "baseRefName": "main",
                "state": "OPEN",
                "isDraft": true,
                "statusCheckRollup": [
                    { "name": "tests", "status": "COMPLETED", "conclusion": "FAILURE" }
                ]
            }
        ]"#;
        let prs = parse_pr_list_json(list_json).unwrap();
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].title, "Add PR picker");
        assert_eq!(prs[0].ci_status, CiRollupStatus::Pending);
        assert_eq!(prs[1].ci_status, CiRollupStatus::Fail);
        assert!(prs[1].is_draft);

        assert_eq!(rollup_ci_status(&[]), CiRollupStatus::Unknown);
        assert_eq!(
            rollup_ci_status(&[PrCheckItem {
                name: "ci".into(),
                status: "COMPLETED".into(),
                conclusion: "SUCCESS".into(),
                details_url: None,
            }]),
            CiRollupStatus::Pass
        );

        let detail_json = br#"{
            "number": 1085,
            "title": "Add PR picker",
            "author": { "login": "octocat" },
            "headRefName": "feature/guided-code-reader",
            "baseRefName": "main",
            "state": "OPEN",
            "isDraft": false,
            "body": "Summary line",
            "files": [{ "path": "src/lib.rs" }],
            "statusCheckRollup": []
        }"#;
        let detail = parse_pr_detail_json(detail_json).unwrap();
        assert_eq!(detail.files, vec!["src/lib.rs"]);
        assert_eq!(detail.body, "Summary line");

        let checks_json = br#"[
            { "name": "clippy", "state": "SUCCESS", "bucket": "pass", "link": "https://example.com/1" },
            { "name": "bad-url", "state": "SUCCESS", "bucket": "pass", "link": "javascript:alert(1)" }
        ]"#;
        let checks = parse_pr_checks_json(checks_json).unwrap();
        assert_eq!(
            checks[0].details_url.as_deref(),
            Some("https://example.com/1")
        );
        assert_eq!(checks[1].details_url, None);
    }

    #[test]
    fn invokes_allowlisted_gh_commands_and_propagates_truncation() {
        let ws = Uuid::new_v4();
        let scm = ScmPrService::default();

        let list_runner = MockGhRunner::with_json(b"[]");
        scm.list_prs(
            &PrListQuery {
                workspace_id: ws,
                state: Some("open".into()),
                limit: Some(10),
            },
            &list_runner,
        )
        .unwrap();
        assert_eq!(
            list_runner.calls.borrow()[0],
            vec![
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                "10",
                "--json",
                "number,title,author,headRefName,baseRefName,state,isDraft,statusCheckRollup",
            ]
        );

        let view_runner = MockGhRunner::with_json(
            br#"{"number":7,"title":"T","author":{"login":"a"},"headRefName":"h","baseRefName":"m","state":"OPEN","isDraft":false,"body":"","files":[],"statusCheckRollup":[]}"#,
        );
        scm.get_pr(
            &PrNumberQuery {
                workspace_id: ws,
                number: 7,
            },
            &view_runner,
        )
        .unwrap();
        assert_eq!(
            view_runner.calls.borrow()[0],
            vec![
                "pr",
                "view",
                "7",
                "--json",
                "number,title,author,headRefName,baseRefName,state,isDraft,body,files,statusCheckRollup",
            ]
        );

        let diff_runner = MockGhRunner::with_output(b"diff --git a/x b/x".to_vec(), true);
        let diff = scm
            .get_pr_diff(
                &PrNumberQuery {
                    workspace_id: ws,
                    number: 7,
                },
                &diff_runner,
            )
            .unwrap();
        assert!(diff.truncated);
        assert_eq!(diff_runner.calls.borrow()[0], vec!["pr", "diff", "7"]);

        let checks_runner = MockGhRunner::with_json(b"[]");
        scm.get_pr_checks(
            &PrNumberQuery {
                workspace_id: ws,
                number: 7,
            },
            &checks_runner,
        )
        .unwrap();
        assert_eq!(
            checks_runner.calls.borrow()[0],
            vec!["pr", "checks", "7", "--json", "name,state,bucket,link"]
        );
    }

    #[test]
    fn post_pr_comment_requires_opt_in_permission_and_explicit_confirmation() {
        let ws = Uuid::new_v4();
        let payload = PostPrCommentPayload {
            workspace_id: ws,
            number: 42,
            body: "Nice cleanup".into(),
            confirmed: true,
        };
        let denied_runner = MockGhRunner::with_json(b"");
        let err = ScmPrService::default()
            .post_pr_comment(&payload, &denied_runner)
            .unwrap_err();
        assert_eq!(err.code(), "PermissionDenied");
        assert!(denied_runner.calls.borrow().is_empty());

        let unconfirmed_runner = MockGhRunner::with_json(b"");
        let err = ScmPrService::with_pr_comment_enabled(true)
            .post_pr_comment(
                &PostPrCommentPayload {
                    confirmed: false,
                    ..payload.clone()
                },
                &unconfirmed_runner,
            )
            .unwrap_err();
        assert_eq!(err.code(), "ConfirmationRequired");
        assert!(unconfirmed_runner.calls.borrow().is_empty());

        let allowed_runner = MockGhRunner::with_json(b"");
        let resp = ScmPrService::with_pr_comment_enabled(true)
            .post_pr_comment(&payload, &allowed_runner)
            .unwrap();
        assert!(resp.posted);
        assert_eq!(resp.number, 42);
        assert_eq!(
            allowed_runner.calls.borrow()[0],
            vec!["pr", "comment", "42", "--body", "Nice cleanup"]
        );
    }
}
