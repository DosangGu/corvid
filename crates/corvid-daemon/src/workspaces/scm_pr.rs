use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use corvid_protocol::wire::{ScmPrQueryRequest, ScmPrQueryResponse};
use corvid_protocol::{MAX_SCM_OUTPUT_BYTES, ProtocolFault, sanitize_fault_message};

const GH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PR_COMMENT_BYTES: usize = 64 * 1024;
const MAX_PR_ARGS: usize = 8;
const MAX_SCM_STDERR_BYTES: usize = 32 * 1024;

fn validate_scm_request(req: &ScmPrQueryRequest) -> Result<Vec<String>, ProtocolFault> {
    if req.args.len() > MAX_PR_ARGS {
        return Err(ProtocolFault::new("InvalidArgument", "too many scm args"));
    }
    for arg in &req.args {
        if arg.len() > 128 || arg.contains('\0') || arg.chars().any(char::is_control) {
            return Err(ProtocolFault::new("InvalidArgument", "invalid scm arg"));
        }
    }

    match req.op.as_str() {
        "list" => {
            let mut argv = vec![
                "pr".to_owned(),
                "list".to_owned(),
                "--json".to_owned(),
                "number,title,state,author,headRefName,baseRefName,updatedAt,url".to_owned(),
                "--limit".to_owned(),
                "30".to_owned(),
            ];
            for arg in &req.args {
                if arg.starts_with('-') {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        &format!("arbitrary flag '{arg}' is not permitted"),
                    ));
                }
                argv.push(arg.clone());
            }
            Ok(argv)
        }
        "view" | "diff" | "checks" | "comments" => {
            let pr = req.pr_number.filter(|&n| n > 0).ok_or_else(|| {
                ProtocolFault::new("InvalidArgument", "positive pr_number is required")
            })?;
            if !req.args.is_empty() {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "extra args are not permitted for this scm op",
                ));
            }
            let pr_str = pr.to_string();
            Ok(match req.op.as_str() {
                "view" => vec![
                    "pr".into(),
                    "view".into(),
                    pr_str,
                    "--json".into(),
                    "number,title,body,state,author,headRefName,baseRefName,additions,deletions,changedFiles,url,mergeable,reviewDecision".into(),
                ],
                "diff" => vec!["pr".into(), "diff".into(), pr_str],
                "checks" => vec!["pr".into(), "checks".into(), pr_str],
                "comments" => vec![
                    "pr".into(),
                    "view".into(),
                    pr_str,
                    "--json".into(),
                    "comments,reviews".into(),
                ],
                _ => unreachable!(),
            })
        }
        // Note: `scm.pr.write` is granted at plugin install/enable time.
        // `req.confirmed` is a plugin-side acknowledgement safety latch (not an
        // interactive host UI prompt).
        "review_comment" => {
            if !req.confirmed {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "scm.pr write operation requires explicit confirmation",
                ));
            }
            let pr = req.pr_number.filter(|&n| n > 0).ok_or_else(|| {
                ProtocolFault::new("InvalidArgument", "positive pr_number is required")
            })?;
            let body = req
                .body_text
                .as_deref()
                .filter(|b| !b.trim().is_empty())
                .ok_or_else(|| {
                    ProtocolFault::new("InvalidArgument", "non-empty body_text is required")
                })?;
            if body.len() > MAX_PR_COMMENT_BYTES {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "comment body exceeds maximum size",
                ));
            }
            Ok(vec![
                "pr".into(),
                "comment".into(),
                pr.to_string(),
                "--body-file".into(),
                "-".into(),
            ])
        }
        other => Err(ProtocolFault::new(
            "InvalidArgument",
            &sanitize_fault_message(&format!("unsupported scm.pr op '{other}'")),
        )),
    }
}

pub(crate) fn query_scm_pr(
    root: &Path,
    req: &ScmPrQueryRequest,
) -> Result<ScmPrQueryResponse, ProtocolFault> {
    let argv = validate_scm_request(req)?;
    let is_write = req.op == "review_comment";

    let mut cmd = Command::new("gh");
    cmd.current_dir(root).args(&argv);

    let out = corvid_protocol::subprocess::run_bounded(
        cmd,
        corvid_protocol::subprocess::RunOptions {
            stdin: is_write
                .then(|| req.body_text.as_deref().map(str::as_bytes))
                .flatten(),
            max_stdout: Some(MAX_SCM_OUTPUT_BYTES + 1),
            max_stderr: Some(MAX_SCM_STDERR_BYTES),
            timeout: GH_TIMEOUT,
            poll_interval: Duration::from_millis(15),
        },
    )
    .map_err(|err| match err {
        corvid_protocol::subprocess::RunError::Spawn(err) if err.kind() == ErrorKind::NotFound => {
            ProtocolFault::new(
                "UnsupportedCapability",
                "gh CLI is not installed on target host",
            )
        }
        corvid_protocol::subprocess::RunError::Spawn(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("spawning gh failed: {err}")),
        ),
        corvid_protocol::subprocess::RunError::TimedOut => {
            ProtocolFault::new("Timeout", "gh command timed out on target host")
        }
        corvid_protocol::subprocess::RunError::Wait(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("waiting for gh failed: {err}")),
        ),
    })?;

    let mut stdout = out.stdout;
    let stderr = out.stderr;
    let truncated = stdout.len() > MAX_SCM_OUTPUT_BYTES;
    if truncated {
        stdout.truncate(MAX_SCM_OUTPUT_BYTES);
    }

    Ok(ScmPrQueryResponse {
        stdout,
        stderr,
        exit_code: out.status.code().unwrap_or(-1),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_scm_ops_pr_numbers_flags_and_confirmation() {
        let list = validate_scm_request(&ScmPrQueryRequest {
            workspace_id: "ws".into(),
            op: "list".into(),
            pr_number: None,
            args: Vec::new(),
            body_text: None,
            confirmed: false,
            host_id: None,
        })
        .unwrap();
        assert_eq!(list[0], "pr");
        assert_eq!(list[1], "list");

        // Arbitrary flags rejected.
        assert!(
            validate_scm_request(&ScmPrQueryRequest {
                workspace_id: "ws".into(),
                op: "list".into(),
                pr_number: None,
                args: vec!["--repo=evil/repo".into()],
                body_text: None,
                confirmed: false,
                host_id: None,
            })
            .is_err()
        );

        // Write without confirmed=true rejected.
        assert!(
            validate_scm_request(&ScmPrQueryRequest {
                workspace_id: "ws".into(),
                op: "review_comment".into(),
                pr_number: Some(42),
                args: Vec::new(),
                body_text: Some("LGTM".into()),
                confirmed: false,
                host_id: None,
            })
            .is_err()
        );

        // Write with confirmed=true accepted.
        let write = validate_scm_request(&ScmPrQueryRequest {
            workspace_id: "ws".into(),
            op: "review_comment".into(),
            pr_number: Some(42),
            args: Vec::new(),
            body_text: Some("LGTM".into()),
            confirmed: true,
            host_id: None,
        })
        .unwrap();
        assert_eq!(write, vec!["pr", "comment", "42", "--body-file", "-"]);
    }
}
