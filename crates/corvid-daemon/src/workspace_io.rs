use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use corvid_protocol::wire::{
    WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirRequest, WorkspaceListDirResponse, WorkspaceReadFileRequest,
    WorkspaceReadFileResponse,
};
use corvid_protocol::{
    MAX_GIT_OUTPUT_BYTES, MAX_WORKSPACE_DIR_ENTRIES, MAX_WORKSPACE_READ_BYTES, ProtocolFault,
    sanitize_fault_message, valid_workspace_relative_path,
};
use uuid::Uuid;

use crate::metadata::MetadataView;

const DEFAULT_READ_BYTES: usize = 128 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GIT_ARGS: usize = 32;
const MAX_GIT_ARG_LEN: usize = 256;

pub(crate) fn resolve_workspace_root(
    metadata: &MetadataView,
    workspace_id: &str,
) -> Result<PathBuf, ProtocolFault> {
    let ws_uuid = Uuid::parse_str(workspace_id)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
    let layout = metadata.display_layout();
    let ws = layout
        .workspaces
        .iter()
        .find(|w| w.id == ws_uuid)
        .ok_or_else(|| ProtocolFault::new("NotFound", "workspace not found"))?;
    let raw = ws
        .directory
        .as_deref()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| {
            ProtocolFault::new("InvalidArgument", "workspace has no configured directory")
        })?;
    let path = bytes_to_path(raw)?;
    dunce::canonicalize(&path).map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("workspace root inaccessible: {err}")),
        )
    })
}

fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf, ProtocolFault> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let s = std::str::from_utf8(bytes)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "workspace path is not UTF-8"))?;
        Ok(PathBuf::from(s))
    }
}

pub(crate) fn is_sensitive_relative_path(relative_path: &str) -> bool {
    let parts: Vec<String> = relative_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut seen_git = false;
    for (idx, part) in parts.iter().enumerate() {
        if part == ".env"
            || part.starts_with(".env.")
            || part == ".envrc"
            || part == ".npmrc"
            || part == ".netrc"
            || part == ".pypirc"
            || part == ".dockercfg"
            || part == ".git-credentials"
            || part == "credentials.json"
            || part == "id_rsa"
            || part == "id_dsa"
            || part == "id_ed25519"
            || part == "id_ed25519_sk"
            || part == "id_ecdsa"
            || part == "id_ecdsa_sk"
            || part.ends_with(".pem")
            || part.ends_with(".key")
            || part.ends_with(".p12")
            || part.ends_with(".pfx")
            || part.ends_with(".ppk")
        {
            return true;
        }
        if part == ".aws" && parts.get(idx + 1).is_some_and(|next| next == "credentials") {
            return true;
        }
        if part == ".kube" && parts.get(idx + 1).is_some_and(|next| next == "config") {
            return true;
        }
        if part == ".docker" && parts.get(idx + 1).is_some_and(|next| next == "config.json") {
            return true;
        }
        if part == ".git" {
            seen_git = true;
        } else if seen_git && part == "config" {
            return true;
        }
    }
    false
}

pub(crate) fn confine_workspace_path(
    root: &Path,
    relative_path: &str,
    allow_empty: bool,
) -> Result<PathBuf, ProtocolFault> {
    if !valid_workspace_relative_path(relative_path, allow_empty) {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid workspace relative path",
        ));
    }
    if is_sensitive_relative_path(relative_path) {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            "access to sensitive credential or environment files is denied",
        ));
    }
    let joined = if relative_path.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative_path)
    };
    let canonical = dunce::canonicalize(&joined).map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("path inaccessible: {err}")),
        )
    })?;
    let rel_canonical = canonical
        .strip_prefix(root)
        .map_err(|_| ProtocolFault::new("PermissionDenied", "path escapes workspace root"))?;
    if !rel_canonical.as_os_str().is_empty()
        && is_sensitive_relative_path(&rel_canonical.to_string_lossy())
    {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            "access to sensitive credential or environment files is denied",
        ));
    }
    Ok(canonical)
}

pub(crate) fn read_workspace_file(
    root: &Path,
    req: &WorkspaceReadFileRequest,
) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
    let target = confine_workspace_path(root, &req.relative_path, false)?;
    let max_bytes = req
        .max_bytes
        .map_or(DEFAULT_READ_BYTES, |n| n as usize)
        .clamp(1, MAX_WORKSPACE_READ_BYTES);
    let offset = req.offset.unwrap_or(0);

    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(&target)
                .map_err(|err| ProtocolFault::new("NotFound", &format!("open failed: {err}")))?
        }
        #[cfg(not(unix))]
        {
            fs::File::open(&target)
                .map_err(|err| ProtocolFault::new("NotFound", &format!("open failed: {err}")))?
        }
    };
    let meta = file
        .metadata()
        .map_err(|err| ProtocolFault::new("NotFound", &format!("stat failed: {err}")))?;
    if !meta.is_file() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "target path is not a regular file",
        ));
    }
    let total_bytes = meta.len();
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| ProtocolFault::new("InvalidArgument", &format!("seek failed: {err}")))?;
    }

    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| ProtocolFault::new("Internal", &format!("read failed: {err}")))?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    let is_binary = buf.iter().take(8192).any(|&b| b == 0);
    Ok(WorkspaceReadFileResponse {
        content: buf,
        truncated,
        total_bytes,
        is_binary,
    })
}

pub(crate) fn list_workspace_dir(
    root: &Path,
    req: &WorkspaceListDirRequest,
) -> Result<WorkspaceListDirResponse, ProtocolFault> {
    let target = confine_workspace_path(root, &req.relative_path, true)?;
    let meta = fs::metadata(&target)
        .map_err(|err| ProtocolFault::new("NotFound", &format!("stat failed: {err}")))?;
    if !meta.is_dir() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "target path is not a directory",
        ));
    }

    let read_dir = fs::read_dir(&target)
        .map_err(|err| ProtocolFault::new("NotFound", &format!("read_dir failed: {err}")))?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for item in read_dir {
        let Ok(entry) = item else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if req.relative_path.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", req.relative_path.trim_end_matches('/'), name)
        };
        if is_sensitive_relative_path(&rel) {
            continue;
        }
        let Ok(canonical) = dunce::canonicalize(entry.path()) else {
            continue;
        };
        let Ok(rel_canonical) = canonical.strip_prefix(root) else {
            continue;
        };
        if !rel_canonical.as_os_str().is_empty()
            && is_sensitive_relative_path(&rel_canonical.to_string_lossy())
        {
            continue;
        }
        let Ok(meta) = fs::metadata(&canonical) else {
            continue;
        };
        if entries.len() >= MAX_WORKSPACE_DIR_ENTRIES {
            truncated = true;
            break;
        }
        entries.push(WorkspaceDirEntry {
            name,
            is_dir: meta.is_dir(),
            size_bytes: if meta.is_file() { meta.len() } else { 0 },
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(WorkspaceListDirResponse { entries, truncated })
}

fn validate_git_op_and_args(op: &str, args: &[String]) -> Result<(), ProtocolFault> {
    if !matches!(op, "status" | "diff" | "log" | "show" | "branch") {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            &sanitize_fault_message(&format!("unsupported git op '{op}'")),
        ));
    }
    if args.len() > MAX_GIT_ARGS {
        return Err(ProtocolFault::new("InvalidArgument", "too many git args"));
    }
    for arg in args {
        if arg.len() > MAX_GIT_ARG_LEN || arg.contains('\0') || arg.chars().any(char::is_control) {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid git argument",
            ));
        }
        let flag = arg.split('=').next().unwrap_or(arg.as_str());
        if matches!(
            flag,
            "-c" | "--config-env"
                | "--git-dir"
                | "--work-tree"
                | "--exec-path"
                | "--ext-diff"
                | "--textconv"
                | "--output"
                | "-o"
                | "--orderfile"
                | "-O"
                | "--upload-pack"
                | "--receive-pack"
                | "--no-index"
                | "--paginate"
                | "--filter"
                | "--show-signature"
        ) || (arg.starts_with("-c") && arg.len() > 2)
            || (arg.starts_with("-o") && arg.len() > 2)
            || (arg.starts_with("-O") && arg.len() > 2)
        {
            return Err(ProtocolFault::new(
                "PermissionDenied",
                &sanitize_fault_message(&format!("git flag '{flag}' is not permitted")),
            ));
        }
        if matches!(op, "show" | "diff") && !arg.starts_with('-') {
            let path_part = arg.split_once(':').map_or(arg.as_str(), |(_, p)| p);
            if is_sensitive_relative_path(arg) || is_sensitive_relative_path(path_part) {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "access to sensitive credential or environment files via git is denied",
                ));
            }
        }
        if op == "branch" {
            let is_mutating_long = matches!(
                flag,
                "--delete"
                    | "--move"
                    | "--copy"
                    | "--force"
                    | "--create-reflog"
                    | "--edit-description"
                    | "--set-upstream-to"
                    | "--unset-upstream"
                    | "--track"
                    | "--no-track"
            );
            let is_mutating_short = flag.starts_with('-')
                && !flag.starts_with("--")
                && flag[1..]
                    .chars()
                    .any(|c| matches!(c, 'd' | 'D' | 'm' | 'M' | 'f' | 'c' | 'C' | 'u'));
            if is_mutating_long || is_mutating_short {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    &sanitize_fault_message(&format!("git branch flag '{flag}' is not permitted")),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn query_workspace_git(
    root: &Path,
    req: &WorkspaceGitQueryRequest,
) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
    validate_git_op_and_args(&req.op, &req.args)?;
    let max_bytes = req
        .max_bytes
        .map_or(MAX_GIT_OUTPUT_BYTES, |n| n as usize)
        .clamp(1, MAX_GIT_OUTPUT_BYTES);

    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.current_dir(root)
        .env("GIT_CEILING_DIRECTORIES", root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["--no-pager", "-c", "core.fsmonitor=false"])
        .arg(&req.op);
    if matches!(req.op.as_str(), "diff" | "show" | "log") {
        cmd.args(["--no-ext-diff", "--no-textconv"]);
    } else if req.op == "branch" {
        cmd.arg("--list");
    }
    cmd.args(&req.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|err| {
        ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("spawning git failed: {err}")),
        )
    })?;
    let mut stdout_pipe = child.stdout.take();
    let reader_handle = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut out);
        }
        out
    });

    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                return Err(ProtocolFault::new(
                    "Timeout",
                    "git command timed out on target host",
                ));
            }
            Err(err) => {
                let _ = reader_handle.join();
                return Err(ProtocolFault::new(
                    "Internal",
                    &format!("waiting for git failed: {err}"),
                ));
            }
        }
    };

    let mut stdout = reader_handle.join().unwrap_or_default();
    let truncated = stdout.len() > max_bytes;
    if truncated {
        stdout.truncate(max_bytes);
    }

    Ok(WorkspaceGitQueryResponse {
        stdout,
        truncated,
        exit_code: status.code().unwrap_or(-1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confines_paths_blocks_traversal_symlinks_and_sensitive_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        fs::create_dir_all(ws.join(".git")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(ws.join("src.rs"), b"fn main() {}\n").unwrap();
        fs::write(ws.join(".env"), b"SECRET=1\n").unwrap();
        fs::write(ws.join(".env.local"), b"SECRET=2\n").unwrap();
        fs::write(ws.join("cert.pem"), b"KEY").unwrap();
        fs::write(ws.join(".git").join("config"), b"[core]\n").unwrap();
        fs::write(outside.join("leak.txt"), b"outside").unwrap();

        let root = dunce::canonicalize(&ws).unwrap();

        assert!(confine_workspace_path(&root, "../outside/leak.txt", false).is_err());
        assert!(confine_workspace_path(&root, ".env", false).is_err());
        assert!(confine_workspace_path(&root, ".env.local", false).is_err());
        assert!(confine_workspace_path(&root, "cert.pem", false).is_err());
        assert!(confine_workspace_path(&root, ".git/config", false).is_err());
        fs::create_dir_all(ws.join(".git/modules/sub")).unwrap();
        fs::write(ws.join(".git/modules/sub/config"), b"[core]\n").unwrap();
        fs::create_dir_all(ws.join(".aws")).unwrap();
        fs::write(ws.join(".aws/credentials"), b"secret\n").unwrap();
        fs::create_dir_all(ws.join(".kube")).unwrap();
        fs::write(ws.join(".kube/config"), b"token\n").unwrap();
        fs::write(ws.join("id_ed25519_sk"), b"key\n").unwrap();
        assert!(confine_workspace_path(&root, ".git/modules/sub/config", false).is_err());
        assert!(confine_workspace_path(&root, ".aws/credentials", false).is_err());
        assert!(confine_workspace_path(&root, ".kube/config", false).is_err());
        assert!(confine_workspace_path(&root, "id_ed25519_sk", false).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("leak.txt"), ws.join("escape_link.txt"))
                .unwrap();
            assert!(confine_workspace_path(&root, "escape_link.txt", false).is_err());
            std::os::unix::fs::symlink(ws.join(".env"), ws.join("env_link.txt")).unwrap();
            assert!(confine_workspace_path(&root, "env_link.txt", false).is_err());
        }

        let resp = read_workspace_file(
            &root,
            &WorkspaceReadFileRequest {
                workspace_id: Uuid::new_v4().to_string(),
                relative_path: "src.rs".to_owned(),
                max_bytes: Some(5),
                offset: None,
            },
        )
        .unwrap();
        assert_eq!(resp.content, b"fn ma");
        assert!(resp.truncated);
        assert!(!resp.is_binary);

        let listing = list_workspace_dir(
            &root,
            &WorkspaceListDirRequest {
                workspace_id: Uuid::new_v4().to_string(),
                relative_path: String::new(),
            },
        )
        .unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"src.rs"));
        assert!(!names.contains(&".env"));
        assert!(!names.contains(&"cert.pem"));
    }

    #[test]
    fn rejects_dangerous_git_ops_and_flags() {
        assert!(validate_git_op_and_args("status", &["--short".into()]).is_ok());
        assert!(validate_git_op_and_args("diff", &["--stat".into()]).is_ok());
        assert!(validate_git_op_and_args("branch", &["--all".into()]).is_ok());
        assert!(validate_git_op_and_args("push", &[]).is_err());
        assert!(
            validate_git_op_and_args("diff", &["-c".into(), "core.fsmonitor=evil".into()]).is_err()
        );
        assert!(validate_git_op_and_args("diff", &["-ccore.fsmonitor=evil".into()]).is_err());
        assert!(validate_git_op_and_args("diff", &["--ext-diff".into()]).is_err());
        assert!(
            validate_git_op_and_args("diff", &["--no-index".into(), "/etc/passwd".into()]).is_err()
        );
        assert!(validate_git_op_and_args("log", &["--git-dir=/tmp/x".into()]).is_err());
        assert!(validate_git_op_and_args("show", &["--output=/tmp/x".into()]).is_err());
        assert!(validate_git_op_and_args("show", &["-o/tmp/x".into()]).is_err());
        assert!(validate_git_op_and_args("diff", &["-O/tmp/x".into()]).is_err());
        assert!(validate_git_op_and_args("diff", &["--orderfile=/tmp/x".into()]).is_err());
        assert!(validate_git_op_and_args("show", &["--show-signature".into()]).is_err());
        assert!(validate_git_op_and_args("show", &["HEAD:.env".into()]).is_err());
        assert!(validate_git_op_and_args("diff", &["--".into(), ".env".into()]).is_err());
        assert!(validate_git_op_and_args("branch", &["-D".into(), "main".into()]).is_err());
        assert!(
            validate_git_op_and_args("branch", &["-m".into(), "a".into(), "b".into()]).is_err()
        );
    }
}
