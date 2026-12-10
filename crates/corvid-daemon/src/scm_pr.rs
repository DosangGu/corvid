use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.current_dir(root)
        .args(&argv)
        .stdin(if is_write {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(ProtocolFault::new(
                "UnsupportedCapability",
                "gh CLI is not installed on target host",
            ));
        }
        Err(err) => {
            return Err(ProtocolFault::new(
                "Internal",
                &sanitize_fault_message(&format!("spawning gh failed: {err}")),
            ));
        }
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe
                .take((MAX_SCM_OUTPUT_BYTES as u64).saturating_add(1))
                .read_to_end(&mut out);
        }
        out
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut err = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.take(MAX_SCM_STDERR_BYTES as u64).read_to_end(&mut err);
        }
        err
    });
    let stdin_handle = if is_write {
        let stdin_pipe = child.stdin.take();
        let body = req.body_text.clone();
        Some(std::thread::spawn(move || {
            if let (Some(mut stdin), Some(body)) = (stdin_pipe, body) {
                let _ = stdin.write_all(body.as_bytes());
            }
        }))
    } else {
        None
    };

    let deadline = Instant::now() + GH_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(15)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(ProtocolFault::new(
                    "Timeout",
                    "gh command timed out on target host",
                ));
            }
            Err(err) => {
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(ProtocolFault::new(
                    "Internal",
                    &sanitize_fault_message(&format!("waiting for gh failed: {err}")),
                ));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }

    let mut stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    let truncated = stdout.len() > MAX_SCM_OUTPUT_BYTES;
    if truncated {
        stdout.truncate(MAX_SCM_OUTPUT_BYTES);
    }

    Ok(ScmPrQueryResponse {
        stdout,
        stderr,
        exit_code: status.code().unwrap_or(-1),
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
        })
        .unwrap();
        assert_eq!(write, vec!["pr", "comment", "42", "--body-file", "-"]);
    }
}
