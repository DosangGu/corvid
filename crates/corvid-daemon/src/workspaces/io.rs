use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use corvid_protocol::wire::{
    WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirRequest, WorkspaceListDirResponse, WorkspaceReadFileRequest,
    WorkspaceReadFileResponse, WorkspaceScmQueryRequest, WorkspaceScmQueryResponse,
};
use corvid_protocol::{
    MAX_GIT_OUTPUT_BYTES, MAX_WORKSPACE_DIR_ENTRIES, MAX_WORKSPACE_READ_BYTES, ProtocolFault,
    sanitize_fault_message, valid_workspace_relative_path,
};
use uuid::Uuid;

use crate::sync::metadata::MetadataView;

const DEFAULT_READ_BYTES: usize = 128 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const SCM_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SCM_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_SCM_STDERR_BYTES: usize = 8 * 1024;
const MAX_SCM_COMMENT_BYTES: usize = 16 * 1024;
const MAX_SCM_PR_LIST: u32 = 30;
const MAX_SCM_PR_NUMBER: u64 = 999_999_999;
const MAX_GIT_ARGS: usize = 32;
const MAX_GIT_ARG_LEN: usize = 256;
const MAX_WORKSPACE_DIR_SCAN: usize = 8192;

const SENSITIVE_GIT_EXCLUDES: &[&str] = &[
    ":(exclude).env",
    ":(exclude)**/.env",
    ":(exclude).env.*",
    ":(exclude)**/.env.*",
    ":(exclude).envrc",
    ":(exclude)**/.envrc",
    ":(exclude).npmrc",
    ":(exclude)**/.npmrc",
    ":(exclude).netrc",
    ":(exclude)**/.netrc",
    ":(exclude).pypirc",
    ":(exclude)**/.pypirc",
    ":(exclude).dockercfg",
    ":(exclude)**/.dockercfg",
    ":(exclude).git-credentials",
    ":(exclude)**/.git-credentials",
    ":(exclude)credentials.json",
    ":(exclude)**/credentials.json",
    ":(exclude)id_rsa",
    ":(exclude)**/id_rsa",
    ":(exclude)id_dsa",
    ":(exclude)**/id_dsa",
    ":(exclude)id_ed25519*",
    ":(exclude)**/id_ed25519*",
    ":(exclude)id_ecdsa*",
    ":(exclude)**/id_ecdsa*",
    ":(exclude)*.pem",
    ":(exclude)**/*.pem",
    ":(exclude)*.key",
    ":(exclude)**/*.key",
    ":(exclude)*.p12",
    ":(exclude)**/*.p12",
    ":(exclude)*.pfx",
    ":(exclude)**/*.pfx",
    ":(exclude)*.ppk",
    ":(exclude)**/*.ppk",
    ":(exclude).aws/credentials",
    ":(exclude)**/.aws/credentials",
    ":(exclude).kube/config",
    ":(exclude)**/.kube/config",
    ":(exclude).docker/config.json",
    ":(exclude)**/.docker/config.json",
];

pub(crate) fn resolve_workspace_root(
    metadata: &MetadataView,
    workspace_id: &str,
) -> Result<PathBuf, ProtocolFault> {
    resolve_workspace_roots(metadata, workspace_id).map(|(_, canonical)| canonical)
}

pub(crate) fn resolve_workspace_roots(
    metadata: &MetadataView,
    workspace_id: &str,
) -> Result<(PathBuf, PathBuf), ProtocolFault> {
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
    let raw_path = bytes_to_path(raw)?;
    let canonical = dunce::canonicalize(&raw_path).map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("workspace root inaccessible: {err}")),
        )
    })?;
    Ok((raw_path, canonical))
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

fn is_requested_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'))
}

fn strip_root_lexical(root: &Path, requested: &Path) -> Option<String> {
    let mut root_parts = root.components();
    let mut req_parts = requested.components();
    for root_comp in &mut root_parts {
        if req_parts.next()? != root_comp {
            return None;
        }
    }
    let mut rel_segments = Vec::new();
    for comp in req_parts {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(seg) => {
                let s = seg.to_str()?;
                rel_segments.push(s);
            }
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return None,
        }
    }
    (!rel_segments.is_empty()).then(|| rel_segments.join("/"))
}

pub(crate) fn confine_workspace_file_request_path(
    raw_root: &Path,
    canonical_root: &Path,
    requested_path: &str,
) -> Result<PathBuf, ProtocolFault> {
    if !is_requested_absolute_path(requested_path) {
        return confine_workspace_path(canonical_root, requested_path, false);
    }
    if requested_path.len() > 1024
        || requested_path.contains('\0')
        || requested_path.chars().any(char::is_control)
    {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid workspace file path",
        ));
    }
    let req_path = Path::new(requested_path);
    if req_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "workspace file path must not contain '..'",
        ));
    }
    let rel = strip_root_lexical(canonical_root, req_path)
        .or_else(|| strip_root_lexical(raw_root, req_path))
        .ok_or_else(|| ProtocolFault::new("PermissionDenied", "path escapes workspace root"))?;
    confine_workspace_path(canonical_root, &rel, false)
}

#[cfg(test)]
pub(crate) fn read_workspace_file(
    root: &Path,
    req: &WorkspaceReadFileRequest,
) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
    read_workspace_file_in_roots(root, root, req)
}

pub(crate) fn read_workspace_file_in_roots(
    raw_root: &Path,
    canonical_root: &Path,
    req: &WorkspaceReadFileRequest,
) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
    let target = confine_workspace_file_request_path(raw_root, canonical_root, &req.relative_path)?;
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
                .map_err(|err| {
                    ProtocolFault::new(
                        "NotFound",
                        &sanitize_fault_message(&format!("open failed: {err}")),
                    )
                })?
        }
        #[cfg(not(unix))]
        {
            fs::File::open(&target).map_err(|err| {
                ProtocolFault::new(
                    "NotFound",
                    &sanitize_fault_message(&format!("open failed: {err}")),
                )
            })?
        }
    };
    let meta = file.metadata().map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("stat failed: {err}")),
        )
    })?;
    if !meta.is_file() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "target path is not a regular file",
        ));
    }
    let total_bytes = meta.len();
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).map_err(|err| {
            ProtocolFault::new(
                "InvalidArgument",
                &sanitize_fault_message(&format!("seek failed: {err}")),
            )
        })?;
    }

    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| {
            ProtocolFault::new(
                "Internal",
                &sanitize_fault_message(&format!("read failed: {err}")),
            )
        })?;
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
    let meta = fs::metadata(&target).map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("stat failed: {err}")),
        )
    })?;
    if !meta.is_dir() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "target path is not a directory",
        ));
    }

    let read_dir = fs::read_dir(&target).map_err(|err| {
        ProtocolFault::new(
            "NotFound",
            &sanitize_fault_message(&format!("read_dir failed: {err}")),
        )
    })?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for (scanned, item) in read_dir.enumerate() {
        if scanned >= MAX_WORKSPACE_DIR_SCAN {
            truncated = true;
            break;
        }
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

struct ValidatedGitArgs {
    has_explicit_paths: bool,
    show_revs: Vec<String>,
}

fn is_safe_git_revision(s: &str) -> bool {
    if s.is_empty()
        || s.len() > MAX_GIT_ARG_LEN
        || s.starts_with('-')
        || s.starts_with('/')
        || s.starts_with('.')
        || s.contains("../")
        || s.contains("..\\")
        || is_sensitive_relative_path(s)
    {
        return false;
    }
    s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'.' | b'_' | b'/' | b'~' | b'^' | b'@' | b'{' | b'}' | b'-'
            )
    })
}

fn is_safe_git_pathspec(s: &str) -> bool {
    valid_workspace_relative_path(s, false)
        && !is_sensitive_relative_path(s)
        && !s.contains(':')
        && !s.contains('*')
        && !s.contains('?')
        && !s.contains('[')
        && !s.contains(']')
}

fn is_safe_git_format(val: &str) -> bool {
    !val.is_empty()
        && !val.contains("%G")
        && !val.contains('\0')
        && !val.chars().any(char::is_control)
}

fn is_safe_filter_text(val: &str) -> bool {
    !val.is_empty()
        && !val.starts_with('-')
        && !val.contains('\0')
        && !val.chars().any(char::is_control)
}

fn validate_git_op_and_args(op: &str, args: &[String]) -> Result<ValidatedGitArgs, ProtocolFault> {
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
    }

    let mut after_dash_dash = false;
    let mut has_explicit_paths = false;
    let mut expect_log_count = false;
    let mut expect_branch_ref = false;
    let mut pre_dash_positional = 0usize;
    let mut show_revs = Vec::new();

    for arg in args {
        if expect_log_count {
            expect_log_count = false;
            if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "expected numeric count after -n",
            ));
        }
        if expect_branch_ref {
            expect_branch_ref = false;
            if is_safe_git_revision(arg) {
                continue;
            }
            return Err(ProtocolFault::new(
                "PermissionDenied",
                "invalid git branch ref argument",
            ));
        }

        if after_dash_dash {
            if !is_safe_git_pathspec(arg) {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "access to sensitive or invalid workspace path via git is denied",
                ));
            }
            has_explicit_paths = true;
            continue;
        }

        if arg == "--" {
            after_dash_dash = true;
            continue;
        }

        match op {
            "status" => {
                if arg.starts_with('-') {
                    let allowed = matches!(
                        arg.as_str(),
                        "--short"
                            | "-s"
                            | "--porcelain"
                            | "--porcelain=v1"
                            | "--porcelain=v2"
                            | "--branch"
                            | "-b"
                            | "--untracked-files=no"
                            | "--untracked-files=normal"
                            | "--untracked-files=all"
                            | "-uno"
                            | "-unormal"
                            | "-uall"
                            | "--ignored=no"
                            | "--renames"
                            | "--no-renames"
                            | "--show-stash"
                            | "--ahead-behind"
                            | "--no-ahead-behind"
                    );
                    if !allowed {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &sanitize_fault_message(&format!(
                                "git status flag '{arg}' is not permitted"
                            )),
                        ));
                    }
                } else if is_safe_git_pathspec(arg) {
                    has_explicit_paths = true;
                } else {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        "invalid path argument for git status",
                    ));
                }
            }
            "branch" => {
                if matches!(arg.as_str(), "--contains" | "--no-contains" | "--points-at") {
                    expect_branch_ref = true;
                    continue;
                }
                let allowed = matches!(
                    arg.as_str(),
                    "--all"
                        | "-a"
                        | "--remotes"
                        | "-r"
                        | "--verbose"
                        | "-v"
                        | "-vv"
                        | "--show-current"
                        | "--merged"
                        | "--no-merged"
                        | "--no-abbrev"
                ) || arg
                    .strip_prefix("--abbrev=")
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    || arg.strip_prefix("--sort=").is_some_and(is_safe_filter_text)
                    || arg
                        .strip_prefix("--format=")
                        .is_some_and(is_safe_git_format);
                if !allowed {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        &sanitize_fault_message(&format!(
                            "git branch argument '{arg}' is not permitted"
                        )),
                    ));
                }
            }
            "diff" => {
                if arg.starts_with('-') {
                    let allowed = matches!(
                        arg.as_str(),
                        "--stat"
                            | "--numstat"
                            | "--shortstat"
                            | "--summary"
                            | "--name-only"
                            | "--name-status"
                            | "--cached"
                            | "--staged"
                            | "--patch"
                            | "-p"
                            | "--no-patch"
                            | "-s"
                            | "--ignore-space-change"
                            | "-b"
                            | "--ignore-all-space"
                            | "-w"
                            | "--ignore-blank-lines"
                            | "--no-color"
                            | "--word-diff=plain"
                            | "--word-diff=porcelain"
                            | "--find-renames"
                            | "-M"
                            | "--find-copies"
                            | "-C"
                            | "--check"
                            | "--dirstat"
                            | "--raw"
                            | "--merge-base"
                    ) || arg
                        .strip_prefix("--unified=")
                        .or_else(|| arg.strip_prefix("-U"))
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
                    if !allowed {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &sanitize_fault_message(&format!(
                                "git diff flag '{arg}' is not permitted"
                            )),
                        ));
                    }
                } else {
                    pre_dash_positional += 1;
                    if pre_dash_positional > 2 || !is_safe_git_revision(arg) {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            "invalid git diff revision argument",
                        ));
                    }
                }
            }
            "log" => {
                if arg == "-n" {
                    expect_log_count = true;
                    continue;
                }
                if arg.starts_with('-') {
                    let allowed = matches!(
                        arg.as_str(),
                        "--oneline"
                            | "--stat"
                            | "--numstat"
                            | "--shortstat"
                            | "--name-only"
                            | "--name-status"
                            | "--graph"
                            | "--decorate"
                            | "--decorate=short"
                            | "--decorate=full"
                            | "--decorate=no"
                            | "--no-decorate"
                            | "--all"
                            | "--branches"
                            | "--tags"
                            | "--remotes"
                            | "--first-parent"
                            | "--merges"
                            | "--no-merges"
                            | "--reverse"
                            | "--abbrev-commit"
                            | "--no-abbrev-commit"
                            | "--patch"
                            | "-p"
                            | "--no-patch"
                            | "-s"
                            | "--date=short"
                            | "--date=iso"
                            | "--date=iso-strict"
                            | "--date=relative"
                            | "--date=unix"
                            | "--no-color"
                    ) || arg
                        .strip_prefix("-n")
                        .or_else(|| arg.strip_prefix("--max-count="))
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                        || arg
                            .strip_prefix("--author=")
                            .is_some_and(is_safe_filter_text)
                        || arg
                            .strip_prefix("--since=")
                            .is_some_and(is_safe_filter_text)
                        || arg
                            .strip_prefix("--until=")
                            .is_some_and(is_safe_filter_text)
                        || arg
                            .strip_prefix("--after=")
                            .is_some_and(is_safe_filter_text)
                        || arg
                            .strip_prefix("--before=")
                            .is_some_and(is_safe_filter_text)
                        || arg
                            .strip_prefix("--format=")
                            .is_some_and(is_safe_git_format)
                        || arg
                            .strip_prefix("--pretty=")
                            .is_some_and(is_safe_git_format);
                    if !allowed {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &sanitize_fault_message(&format!(
                                "git log flag '{arg}' is not permitted"
                            )),
                        ));
                    }
                } else if !is_safe_git_revision(arg) {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        "invalid git log revision argument",
                    ));
                }
            }
            "show" => {
                if arg.starts_with('-') {
                    let allowed = matches!(
                        arg.as_str(),
                        "--stat"
                            | "--numstat"
                            | "--shortstat"
                            | "--summary"
                            | "--name-only"
                            | "--name-status"
                            | "--patch"
                            | "-p"
                            | "--no-patch"
                            | "-s"
                            | "--oneline"
                            | "--no-color"
                    ) || arg
                        .strip_prefix("--format=")
                        .is_some_and(is_safe_git_format)
                        || arg
                            .strip_prefix("--pretty=")
                            .is_some_and(is_safe_git_format);
                    if !allowed {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            &sanitize_fault_message(&format!(
                                "git show flag '{arg}' is not permitted"
                            )),
                        ));
                    }
                } else if let Some((rev, path)) = arg.split_once(':') {
                    if !is_safe_git_revision(rev) || !is_safe_git_pathspec(path) {
                        return Err(ProtocolFault::new(
                            "PermissionDenied",
                            "access to sensitive or invalid path via git show is denied",
                        ));
                    }
                    has_explicit_paths = true;
                } else if is_safe_git_revision(arg) {
                    show_revs.push(arg.clone());
                } else {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        "invalid git show argument",
                    ));
                }
            }
            _ => unreachable!(),
        }
    }

    if expect_log_count || expect_branch_ref {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "incomplete git flag argument",
        ));
    }

    Ok(ValidatedGitArgs {
        has_explicit_paths,
        show_revs,
    })
}

fn new_git_command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.current_dir(root)
        .env("GIT_CEILING_DIRECTORIES", root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.editor=false",
            "-c",
            "gpg.program=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "diff.external=false",
            "-c",
            "protocol.ext.allow=never",
        ]);
    cmd
}

fn ensure_inside_git_work_tree(root: &Path) -> Result<(), ProtocolFault> {
    let mut cmd = new_git_command(root);
    cmd.args(["rev-parse", "--is-inside-work-tree"]);
    let out = corvid_protocol::subprocess::run_bounded(
        cmd,
        corvid_protocol::subprocess::RunOptions {
            stdin: None,
            max_stdout: Some(64),
            max_stderr: None,
            timeout: GIT_TIMEOUT,
            poll_interval: Duration::from_millis(10),
        },
    )
    .map_err(|err| match err {
        corvid_protocol::subprocess::RunError::Spawn(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("spawning git failed: {err}")),
        ),
        corvid_protocol::subprocess::RunError::TimedOut => {
            ProtocolFault::new("Timeout", "git command timed out on target host")
        }
        corvid_protocol::subprocess::RunError::Wait(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("waiting for git failed: {err}")),
        ),
    })?;
    if !out.status.success() || out.stdout.trim_ascii() != b"true" {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "workspace is not a git working tree",
        ));
    }
    Ok(())
}

fn ensure_non_blob_show_revs(root: &Path, revs: &[String]) -> Result<(), ProtocolFault> {
    for rev in revs {
        let mut cmd = new_git_command(root);
        cmd.args(["cat-file", "-t", rev]);
        let out = corvid_protocol::subprocess::run_bounded(
            cmd,
            corvid_protocol::subprocess::RunOptions {
                stdin: None,
                max_stdout: Some(64),
                max_stderr: None,
                timeout: GIT_TIMEOUT,
                poll_interval: Duration::from_millis(10),
            },
        )
        .map_err(|err| match err {
            corvid_protocol::subprocess::RunError::Spawn(err) => ProtocolFault::new(
                "Internal",
                &sanitize_fault_message(&format!("spawning git failed: {err}")),
            ),
            corvid_protocol::subprocess::RunError::TimedOut => {
                ProtocolFault::new("Timeout", "git command timed out on target host")
            }
            corvid_protocol::subprocess::RunError::Wait(err) => ProtocolFault::new(
                "Internal",
                &sanitize_fault_message(&format!("waiting for git failed: {err}")),
            ),
        })?;
        if out.status.success() {
            let kind = out.stdout.trim_ascii();
            if kind == b"blob" || kind == b"tree" {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "direct git show on raw blob or tree objects is not permitted",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn build_scm_gh_args(
    req: &WorkspaceScmQueryRequest,
) -> Result<Vec<String>, ProtocolFault> {
    let require_pr_number = || -> Result<u64, ProtocolFault> {
        let num = req
            .pr_number
            .ok_or_else(|| ProtocolFault::new("InvalidArgument", "missing pr_number"))?;
        if num == 0 || num > MAX_SCM_PR_NUMBER {
            return Err(ProtocolFault::new("InvalidArgument", "invalid pr_number"));
        }
        Ok(num)
    };
    match req.op.as_str() {
        "pr_list" => {
            let state = req.state.as_deref().unwrap_or("open");
            if !matches!(state, "open" | "closed" | "merged" | "all") {
                return Err(ProtocolFault::new("InvalidArgument", "invalid PR state"));
            }
            let limit = req
                .limit
                .unwrap_or(MAX_SCM_PR_LIST)
                .clamp(1, MAX_SCM_PR_LIST);
            Ok(vec![
                "pr".to_owned(),
                "list".to_owned(),
                "--state".to_owned(),
                state.to_owned(),
                "--limit".to_owned(),
                limit.to_string(),
                "--json".to_owned(),
                "number,title,author,headRefName,baseRefName,state,isDraft,statusCheckRollup"
                    .to_owned(),
            ])
        }
        "pr_view" => {
            let num = require_pr_number()?;
            Ok(vec![
                "pr".to_owned(),
                "view".to_owned(),
                num.to_string(),
                "--json".to_owned(),
                "number,title,author,headRefName,baseRefName,state,isDraft,body,files,statusCheckRollup"
                    .to_owned(),
            ])
        }
        "pr_diff" => {
            let num = require_pr_number()?;
            Ok(vec!["pr".to_owned(), "diff".to_owned(), num.to_string()])
        }
        "pr_checks" => {
            let num = require_pr_number()?;
            Ok(vec![
                "pr".to_owned(),
                "checks".to_owned(),
                num.to_string(),
                "--json".to_owned(),
                "name,state,bucket,link".to_owned(),
            ])
        }
        "pr_comment" => {
            let num = require_pr_number()?;
            let body = req
                .body
                .as_deref()
                .ok_or_else(|| ProtocolFault::new("InvalidArgument", "missing PR comment body"))?;
            let trimmed = body.trim();
            if trimmed.is_empty() || body.len() > MAX_SCM_COMMENT_BYTES || body.contains('\0') {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "invalid PR comment body",
                ));
            }
            Ok(vec![
                "pr".to_owned(),
                "comment".to_owned(),
                num.to_string(),
                "--body".to_owned(),
                body.to_owned(),
            ])
        }
        _ => Err(ProtocolFault::new(
            "InvalidArgument",
            "unsupported SCM operation",
        )),
    }
}

pub(crate) fn query_workspace_scm(
    root: &Path,
    req: &WorkspaceScmQueryRequest,
) -> Result<WorkspaceScmQueryResponse, ProtocolFault> {
    let args = build_scm_gh_args(req)?;
    ensure_inside_git_work_tree(root)?;
    let max_bytes = (req.max_bytes.unwrap_or(MAX_SCM_OUTPUT_BYTES as u32) as usize)
        .clamp(1, MAX_SCM_OUTPUT_BYTES);
    let mut cmd = Command::new("gh");
    cmd.current_dir(root)
        .args(&args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1");
    let out = corvid_protocol::subprocess::run_bounded(
        cmd,
        corvid_protocol::subprocess::RunOptions {
            stdin: None,
            max_stdout: Some(max_bytes.saturating_add(1)),
            max_stderr: Some(MAX_SCM_STDERR_BYTES),
            timeout: SCM_TIMEOUT,
            poll_interval: Duration::from_millis(10),
        },
    )
    .map_err(|err| match err {
        corvid_protocol::subprocess::RunError::Spawn(err) => ProtocolFault::new(
            "Unavailable",
            &sanitize_fault_message(&format!("failed to launch gh: {err}")),
        ),
        corvid_protocol::subprocess::RunError::TimedOut => {
            ProtocolFault::new("Timeout", "gh command timed out on target host")
        }
        corvid_protocol::subprocess::RunError::Wait(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("waiting for gh failed: {err}")),
        ),
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("gh exited with status {}", out.status)
        } else {
            let clipped: String = detail.chars().take(240).collect();
            format!("gh failed: {clipped}")
        };
        return Err(ProtocolFault::new(
            "CommandFailed",
            &sanitize_fault_message(&msg),
        ));
    }
    let mut stdout = out.stdout;
    let truncated = stdout.len() > max_bytes;
    if truncated {
        stdout.truncate(max_bytes);
    }
    Ok(WorkspaceScmQueryResponse {
        stdout,
        truncated,
        exit_code: 0,
    })
}

pub(crate) fn query_workspace_git(
    root: &Path,
    req: &WorkspaceGitQueryRequest,
) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
    let validated = validate_git_op_and_args(&req.op, &req.args)?;
    if req.op == "diff" {
        ensure_inside_git_work_tree(root)?;
    }
    if req.op == "show" && !validated.show_revs.is_empty() {
        ensure_non_blob_show_revs(root, &validated.show_revs)?;
    }

    let max_bytes = req
        .max_bytes
        .map_or(MAX_GIT_OUTPUT_BYTES, |n| n as usize)
        .clamp(1, MAX_GIT_OUTPUT_BYTES);

    let mut cmd = new_git_command(root);
    cmd.arg(&req.op);
    if matches!(req.op.as_str(), "diff" | "show" | "log") {
        cmd.args(["--no-ext-diff", "--no-textconv"]);
    } else if req.op == "branch" {
        cmd.arg("--list");
    }
    cmd.args(&req.args);
    if matches!(req.op.as_str(), "diff" | "show" | "log") && !validated.has_explicit_paths {
        if !req.args.iter().any(|a| a == "--") {
            cmd.arg("--");
        }
        cmd.arg(".").args(SENSITIVE_GIT_EXCLUDES);
    }
    let out = corvid_protocol::subprocess::run_bounded(
        cmd,
        corvid_protocol::subprocess::RunOptions {
            stdin: None,
            max_stdout: Some(max_bytes.saturating_add(1)),
            max_stderr: None,
            timeout: GIT_TIMEOUT,
            poll_interval: Duration::from_millis(10),
        },
    )
    .map_err(|err| match err {
        corvid_protocol::subprocess::RunError::Spawn(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("spawning git failed: {err}")),
        ),
        corvid_protocol::subprocess::RunError::TimedOut => {
            ProtocolFault::new("Timeout", "git command timed out on target host")
        }
        corvid_protocol::subprocess::RunError::Wait(err) => ProtocolFault::new(
            "Internal",
            &sanitize_fault_message(&format!("waiting for git failed: {err}")),
        ),
    })?;

    let mut stdout = out.stdout;
    let truncated = stdout.len() > max_bytes;
    if truncated {
        stdout.truncate(max_bytes);
    }

    Ok(WorkspaceGitQueryResponse {
        stdout,
        truncated,
        exit_code: out.status.code().unwrap_or(-1),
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

        // Absolute paths inside workspace root are accepted after lexical stripping.
        let abs_src = root.join("src.rs");
        assert!(
            confine_workspace_file_request_path(&root, &root, &abs_src.to_string_lossy()).is_ok()
        );
        let abs_resp = read_workspace_file_in_roots(
            &root,
            &root,
            &WorkspaceReadFileRequest {
                workspace_id: Uuid::new_v4().to_string(),
                relative_path: abs_src.to_string_lossy().into_owned(),
                max_bytes: Some(5),
                offset: Some(0),
                host_id: None,
            },
        )
        .unwrap();
        assert_eq!(abs_resp.content, b"fn ma");

        // Absolute paths outside root, with '..', or targeting sensitive files are denied.
        assert!(
            confine_workspace_file_request_path(
                &root,
                &root,
                &outside.join("leak.txt").to_string_lossy(),
            )
            .is_err()
        );
        assert!(
            confine_workspace_file_request_path(
                &root,
                &root,
                &root.join(".env").to_string_lossy(),
            )
            .is_err()
        );
        assert!(
            confine_workspace_file_request_path(
                &root,
                &root,
                &format!("{}/../outside/leak.txt", root.display()),
            )
            .is_err()
        );
        assert!(confine_workspace_file_request_path(&root, &root, "/etc/passwd").is_err());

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
                host_id: None,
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
                host_id: None,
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
        // Wave 2 bypass regressions:
        assert!(
            validate_git_op_and_args("diff", &["/dev/null".into(), "/etc/hostname".into()])
                .is_err()
        );
        assert!(
            validate_git_op_and_args("log", &["-p".into(), "--".into(), ".env".into()]).is_err()
        );
        assert!(validate_git_op_and_args("show", &[":0:.env".into()]).is_err());
        assert!(validate_git_op_and_args("diff", &["--".into(), ":(glob).en*".into()]).is_err());
        assert!(validate_git_op_and_args("branch", &["--no-list".into()]).is_err());
        assert!(
            validate_git_op_and_args("branch", &["--mov".into(), "a".into(), "b".into()]).is_err()
        );
        assert!(validate_git_op_and_args("branch", &["--edit-desc".into()]).is_err());
        assert!(validate_git_op_and_args("branch", &["--delete-merged".into()]).is_err());
        assert!(validate_git_op_and_args("log", &["--format=%GG".into()]).is_err());
        assert!(
            validate_git_op_and_args("log", &["--oneline".into(), "-n".into(), "10".into()])
                .is_ok()
        );
        assert!(
            validate_git_op_and_args(
                "diff",
                &["HEAD~1..HEAD".into(), "--".into(), "src/lib.rs".into()]
            )
            .is_ok()
        );
        assert!(validate_git_op_and_args("show", &["HEAD:Cargo.toml".into()]).is_ok());
    }

    #[test]
    fn query_workspace_git_excludes_sensitive_files_and_blocks_no_index() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let run_git = |args: &[&str]| {
            Command::new("git")
                .current_dir(&ws)
                .args(args)
                .status()
                .unwrap();
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        fs::write(ws.join("main.rs"), b"fn main() {}\n").unwrap();
        fs::write(ws.join(".env"), b"TOP_SECRET_VALUE=12345\n").unwrap();
        run_git(&["add", "main.rs", ".env"]);
        run_git(&["commit", "-m", "init"]);

        let root = dunce::canonicalize(&ws).unwrap();
        let log_resp = query_workspace_git(
            &root,
            &WorkspaceGitQueryRequest {
                workspace_id: Uuid::new_v4().to_string(),
                op: "log".into(),
                args: vec!["-p".into()],
                max_bytes: None,
                host_id: None,
            },
        )
        .unwrap();
        let log_text = String::from_utf8_lossy(&log_resp.stdout);
        assert!(log_text.contains("fn main()"));
        assert!(!log_text.contains("TOP_SECRET_VALUE"));

        let show_resp = query_workspace_git(
            &root,
            &WorkspaceGitQueryRequest {
                workspace_id: Uuid::new_v4().to_string(),
                op: "show".into(),
                args: vec!["HEAD".into()],
                max_bytes: None,
                host_id: None,
            },
        )
        .unwrap();
        let show_text = String::from_utf8_lossy(&show_resp.stdout);
        assert!(show_text.contains("fn main()"));
        assert!(!show_text.contains("TOP_SECRET_VALUE"));

        // Diff outside a git repo must be rejected (no implicit --no-index).
        let non_git = dir.path().join("plain");
        fs::create_dir_all(&non_git).unwrap();
        assert!(
            query_workspace_git(
                &dunce::canonicalize(&non_git).unwrap(),
                &WorkspaceGitQueryRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    op: "diff".into(),
                    args: vec!["--stat".into()],
                    max_bytes: None,
                    host_id: None,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn validates_and_builds_allowlisted_scm_gh_args() {
        let base = WorkspaceScmQueryRequest {
            workspace_id: Uuid::new_v4().to_string(),
            op: "pr_list".into(),
            state: None,
            limit: Some(99),
            pr_number: None,
            body: None,
            max_bytes: None,
            host_id: None,
        };
        let list_args = build_scm_gh_args(&base).unwrap();
        assert_eq!(
            &list_args[..6],
            &["pr", "list", "--state", "open", "--limit", "30"]
        );

        let view_args = build_scm_gh_args(&WorkspaceScmQueryRequest {
            op: "pr_view".into(),
            pr_number: Some(42),
            ..base.clone()
        })
        .unwrap();
        assert_eq!(&view_args[..3], &["pr", "view", "42"]);

        let diff_args = build_scm_gh_args(&WorkspaceScmQueryRequest {
            op: "pr_diff".into(),
            pr_number: Some(42),
            ..base.clone()
        })
        .unwrap();
        assert_eq!(diff_args, vec!["pr", "diff", "42"]);

        let checks_args = build_scm_gh_args(&WorkspaceScmQueryRequest {
            op: "pr_checks".into(),
            pr_number: Some(42),
            ..base.clone()
        })
        .unwrap();
        assert_eq!(&checks_args[..3], &["pr", "checks", "42"]);

        let comment_args = build_scm_gh_args(&WorkspaceScmQueryRequest {
            op: "pr_comment".into(),
            pr_number: Some(42),
            body: Some("Looks clean!".into()),
            ..base.clone()
        })
        .unwrap();
        assert_eq!(
            comment_args,
            vec!["pr", "comment", "42", "--body", "Looks clean!"]
        );

        assert!(
            build_scm_gh_args(&WorkspaceScmQueryRequest {
                op: "repo_delete".into(),
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            build_scm_gh_args(&WorkspaceScmQueryRequest {
                op: "pr_list".into(),
                state: Some("invalid".into()),
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            build_scm_gh_args(&WorkspaceScmQueryRequest {
                op: "pr_diff".into(),
                pr_number: Some(0),
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            build_scm_gh_args(&WorkspaceScmQueryRequest {
                op: "pr_comment".into(),
                pr_number: Some(1),
                body: Some("   ".into()),
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            build_scm_gh_args(&WorkspaceScmQueryRequest {
                op: "pr_comment".into(),
                pr_number: Some(1),
                body: Some("bad\0body".into()),
                ..base
            })
            .is_err()
        );
    }
}
