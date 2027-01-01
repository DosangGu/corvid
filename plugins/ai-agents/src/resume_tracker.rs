use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use corvid_plugin_sdk::{
    ClearPaneResumeRequest, HubEvent, RegisterPaneResumeRequest, TerminalInfo, TerminalProcessInfo,
};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use uuid::Uuid;

use crate::intelligence::AgentStateEngine;
use crate::providers::{ProviderCatalog, ProviderId, valid_session_id};
use crate::sessions::{is_nested_remote, valid_reported_cwd};

const MAX_SESSION_JSON_BYTES: u64 = 64 * 1024;
const MAX_SQLITE_DB_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SQLITE_WAL_BYTES: u64 = 64 * 1024 * 1024;
const SQLITE_MATCH_LIMIT: usize = 32;

const TRACKED_PROVIDERS: &[&str] = &["claude", "codex", "antigravity"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneResumeAction {
    Register(RegisterPaneResumeRequest),
    Clear(ClearPaneResumeRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredResume {
    argv: Vec<String>,
    cwd: Option<String>,
    cwd_required: bool,
    owner_pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct PaneResumeTracker {
    home_dir: Option<PathBuf>,
    scratch_dir: Option<PathBuf>,
    local_hostname: Option<String>,
    registered: HashMap<(Uuid, Uuid, Uuid), RegisteredResume>,
}

impl Default for PaneResumeTracker {
    fn default() -> Self {
        Self::with_paths(
            default_home_dir(),
            default_scratch_dir(),
            default_local_hostname(),
        )
    }
}

impl PaneResumeTracker {
    pub fn with_paths(
        home_dir: Option<PathBuf>,
        scratch_dir: Option<PathBuf>,
        local_hostname: Option<String>,
    ) -> Self {
        Self {
            home_dir,
            scratch_dir,
            local_hostname: local_hostname
                .map(|host| host.trim().to_owned())
                .filter(|host| !host.is_empty()),
            registered: HashMap::new(),
        }
    }

    pub fn plan_updates(
        &mut self,
        events: &[HubEvent],
        engine: &AgentStateEngine,
        catalog: &ProviderCatalog,
    ) -> Vec<PaneResumeAction> {
        let mut actions = Vec::new();
        for event in events {
            match event {
                HubEvent::HostStateChanged(host) => {
                    if let Some(next_epoch) = host.epoch {
                        self.registered
                            .retain(|&(h, e, _), _| h != host.host_id || e == next_epoch);
                    }
                }
                HubEvent::TerminalRemoved { key } => {
                    self.registered
                        .remove(&(key.host_id, key.epoch, key.pane_id));
                }
                HubEvent::TerminalUpserted(term) => {
                    let key = (term.key.host_id, term.key.epoch, term.key.pane_id);
                    let latest = engine.terminal(key).unwrap_or(term);
                    if let Some(action) = self.plan_terminal(latest, engine, catalog) {
                        actions.push(action);
                    }
                }
            }
        }
        actions
    }

    pub fn commit_action(&mut self, action: &PaneResumeAction) {
        match action {
            PaneResumeAction::Register(req) => {
                let Some(host_id) = req.host_id else {
                    return;
                };
                self.registered.insert(
                    (host_id, req.epoch, req.pane_id),
                    RegisteredResume {
                        argv: req.argv.clone(),
                        cwd: req.cwd.clone(),
                        cwd_required: req.cwd_required,
                        owner_pid: req.owner_pid,
                    },
                );
            }
            PaneResumeAction::Clear(req) => {
                let Some(host_id) = req.host_id else {
                    return;
                };
                self.registered.remove(&(host_id, req.epoch, req.pane_id));
            }
        }
    }

    fn plan_terminal(
        &self,
        term: &TerminalInfo,
        engine: &AgentStateEngine,
        catalog: &ProviderCatalog,
    ) -> Option<PaneResumeAction> {
        if !term.is_live {
            return None;
        }
        let host_label = engine.host(term.key.host_id).map(|h| h.label.as_str());
        if is_nested_remote(&term.execution_context, host_label) {
            return None;
        }
        let key = (term.key.host_id, term.key.epoch, term.key.pane_id);
        let is_local = self.is_local_host(host_label);

        let proc_provider = term.process.as_ref().and_then(detect_process_provider);
        let osc_provider = term
            .program_status
            .as_ref()
            .and_then(|status| catalog.resolve_osc_app(&status.app))
            .map(|pid| pid.as_str().to_owned())
            .filter(|pid| TRACKED_PROVIDERS.contains(&pid.as_str()));

        let active_provider = proc_provider.or(osc_provider.as_deref());
        let Some(provider_id) = active_provider else {
            if self.registered.contains_key(&key)
                && term.process.is_some()
                && term.program_status.is_none()
            {
                return Some(PaneResumeAction::Clear(ClearPaneResumeRequest {
                    host_id: Some(term.key.host_id),
                    epoch: term.key.epoch,
                    pane_id: term.key.pane_id,
                }));
            }
            return None;
        };

        let matching_proc = term
            .process
            .as_ref()
            .filter(|proc| detect_process_provider(proc) == Some(provider_id));
        let owner_pid = matching_proc.map(|proc| proc.pid);

        // Do not overwrite an existing registration with a transient child tool
        // (e.g. `git`) while `program_status` still reports the agent.
        if matching_proc.is_none() && self.registered.contains_key(&key) {
            return None;
        }

        let resolved =
            self.resolve_session(provider_id, term, matching_proc, engine, catalog, is_local)?;

        let desired = RegisteredResume {
            argv: resolved.argv,
            cwd: resolved.cwd,
            cwd_required: resolved.cwd_required,
            owner_pid,
        };
        if self.registered.get(&key) == Some(&desired) {
            return None;
        }

        Some(PaneResumeAction::Register(RegisterPaneResumeRequest {
            host_id: Some(term.key.host_id),
            epoch: term.key.epoch,
            pane_id: term.key.pane_id,
            argv: desired.argv,
            cwd: desired.cwd,
            cwd_required: desired.cwd_required,
            owner_pid: desired.owner_pid,
        }))
    }

    fn is_local_host(&self, host_label: Option<&str>) -> bool {
        let Some(label) = host_label.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if label.eq_ignore_ascii_case("local") {
            return true;
        }
        let Some(local) = self.local_hostname.as_deref() else {
            return false;
        };
        if label.eq_ignore_ascii_case(local) {
            return true;
        }
        let label_short = label.split('.').next().unwrap_or(label);
        let local_short = local.split('.').next().unwrap_or(local);
        !label_short.is_empty() && label_short.eq_ignore_ascii_case(local_short)
    }

    fn resolve_session(
        &self,
        provider_id: &str,
        term: &TerminalInfo,
        matching_proc: Option<&TerminalProcessInfo>,
        engine: &AgentStateEngine,
        catalog: &ProviderCatalog,
        is_local: bool,
    ) -> Option<ResolvedTarget> {
        let fallback_cwd = matching_proc
            .and_then(|proc| proc.cwd.as_deref())
            .filter(|cwd| is_absolute_path(cwd))
            .map(str::to_owned)
            .or_else(|| valid_reported_cwd(term.reported_directory.as_ref()).map(str::to_owned));

        let saved_session_id = engine
            .saved_session(term.key.host_id, term.key.pane_id)
            .filter(|rec| rec.verified && rec.provider_id == provider_id)
            .map(|rec| rec.session_id.as_str())
            .filter(|id| valid_session_id(id));

        let status_title = term
            .program_status
            .as_ref()
            .map(|status| status.title.trim())
            .filter(|title| !title.is_empty());

        let (session_id, explicit_cwd) = match provider_id {
            "claude" => self.resolve_claude(matching_proc, saved_session_id, is_local)?,
            "antigravity" => self.resolve_antigravity(
                matching_proc,
                saved_session_id,
                status_title,
                fallback_cwd.as_deref(),
                is_local,
            )?,
            "codex" => self.resolve_codex(
                matching_proc,
                saved_session_id,
                status_title,
                fallback_cwd.as_deref(),
                is_local,
            )?,
            _ => return None,
        };

        if !valid_session_id(&session_id) {
            return None;
        }
        let parsed_provider = ProviderId::parse(provider_id)?;
        let spec = catalog
            .resolve_resume_spec(&parsed_provider, &session_id)
            .ok()?;
        let mut argv = Vec::with_capacity(1 + spec.argv.len());
        argv.push(spec.program);
        argv.extend(spec.argv);
        let cwd = explicit_cwd
            .filter(|path| is_absolute_path(path))
            .or(fallback_cwd);
        let cwd_required = cwd.is_some();
        Some(ResolvedTarget {
            argv,
            cwd,
            cwd_required,
        })
    }

    fn resolve_claude(
        &self,
        matching_proc: Option<&TerminalProcessInfo>,
        saved_session_id: Option<&str>,
        is_local: bool,
    ) -> Option<(String, Option<String>)> {
        if is_local
            && let Some(proc) = matching_proc
            && let Some(home) = self.home_dir.as_deref()
            && let Some(found) = read_claude_session_file(home, proc.pid)
        {
            return Some(found);
        }
        if let Some(proc) = matching_proc
            && let Some(id) = extract_flag_value(
                &proc.argv,
                &["--resume", "-r", "--session-id"],
                &["--resume=", "--session-id="],
            )
        {
            return Some((id, None));
        }
        saved_session_id.map(|id| (id.to_owned(), None))
    }

    fn resolve_antigravity(
        &self,
        matching_proc: Option<&TerminalProcessInfo>,
        saved_session_id: Option<&str>,
        status_title: Option<&str>,
        cwd: Option<&str>,
        is_local: bool,
    ) -> Option<(String, Option<String>)> {
        if let Some(proc) = matching_proc
            && let Some(id) = extract_flag_value(
                &proc.argv,
                &["--resume", "--conversation", "--conversation-id"],
                &["--resume=", "--conversation=", "--conversation-id="],
            )
        {
            return Some((id, None));
        }
        if let Some(id) = saved_session_id {
            return Some((id.to_owned(), None));
        }
        if is_local
            && let (Some(home), Some(title), Some(cwd)) =
                (self.home_dir.as_deref(), status_title, cwd)
        {
            let db_path = home
                .join(".gemini")
                .join("antigravity-cli")
                .join("conversation_summaries.db");
            let id = lookup_antigravity_unique_conversation(
                &db_path,
                self.scratch_dir.as_deref(),
                title,
                cwd,
            )?;
            return Some((id, None));
        }
        None
    }

    fn resolve_codex(
        &self,
        matching_proc: Option<&TerminalProcessInfo>,
        saved_session_id: Option<&str>,
        status_title: Option<&str>,
        cwd: Option<&str>,
        is_local: bool,
    ) -> Option<(String, Option<String>)> {
        if let Some(proc) = matching_proc
            && let Some(id) = extract_codex_resume_id(&proc.argv)
        {
            return Some((id, None));
        }
        if let Some(id) = saved_session_id {
            return Some((id.to_owned(), None));
        }
        if is_local
            && let (Some(home), Some(title), Some(cwd)) =
                (self.home_dir.as_deref(), status_title, cwd)
            && let Some(db_path) = find_latest_codex_state_db(&home.join(".codex"))
        {
            let id = lookup_codex_unique_thread(&db_path, self.scratch_dir.as_deref(), title, cwd)?;
            return Some((id, None));
        }
        None
    }
}

struct ResolvedTarget {
    argv: Vec<String>,
    cwd: Option<String>,
    cwd_required: bool,
}

#[derive(Deserialize)]
struct ClaudeSessionFile {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    cwd: Option<String>,
}

fn read_claude_session_file(home: &Path, pid: u32) -> Option<(String, Option<String>)> {
    let path = home
        .join(".claude")
        .join("sessions")
        .join(format!("{pid}.json"));
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SESSION_JSON_BYTES {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let parsed: ClaudeSessionFile = serde_json::from_slice(&bytes).ok()?;
    if let Some(file_pid) = parsed.pid
        && file_pid != pid
    {
        return None;
    }
    if !valid_session_id(&parsed.session_id) {
        return None;
    }
    let cwd = parsed.cwd.filter(|dir| is_absolute_path(dir));
    Some((parsed.session_id, cwd))
}

fn find_latest_codex_state_db(codex_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(codex_dir).ok()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(num_str) = name_str
            .strip_prefix("state_")
            .and_then(|rest| rest.strip_suffix(".sqlite"))
        else {
            continue;
        };
        let Ok(version) = num_str.parse::<u32>() else {
            continue;
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(best_ver, _)| version > *best_ver)
        {
            best = Some((version, path));
        }
    }
    best.map(|(_, path)| path)
}

fn lookup_antigravity_unique_conversation(
    db_path: &Path,
    scratch_dir: Option<&Path>,
    title: &str,
    cwd: &str,
) -> Option<String> {
    let target_cwd = normalize_path_for_match(cwd)?;
    let matches = with_sqlite_ro(db_path, scratch_dir, |conn| {
        let mut stmt = conn.prepare(
            "SELECT conversation_id, workspace_uris \
             FROM conversation_summaries \
             WHERE non_top_level = 0 AND killed = 0 AND title = ?1 \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![title, SQLITE_MATCH_LIMIT as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, uris_json) = row?;
            let Ok(uris) = serde_json::from_str::<Vec<String>>(&uris_json) else {
                continue;
            };
            if uris
                .iter()
                .filter_map(|uri| normalize_path_for_match(uri))
                .any(|uri| uri == target_cwd)
                && valid_session_id(&id)
            {
                found.push(id);
            }
        }
        Ok(found)
    })?;
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

fn lookup_codex_unique_thread(
    db_path: &Path,
    scratch_dir: Option<&Path>,
    title: &str,
    cwd: &str,
) -> Option<String> {
    let target_cwd = normalize_path_for_match(cwd)?;
    let matches = with_sqlite_ro(db_path, scratch_dir, |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, cwd \
             FROM threads \
             WHERE archived = 0 AND title = ?1 \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![title, SQLITE_MATCH_LIMIT as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (id, row_cwd) = row?;
            if normalize_path_for_match(&row_cwd).as_deref() == Some(target_cwd.as_str())
                && valid_session_id(&id)
            {
                found.push(id);
            }
        }
        Ok(found)
    })?;
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn with_sqlite_ro<T, F>(db_path: &Path, scratch_dir: Option<&Path>, query: F) -> Option<T>
where
    F: Fn(&Connection) -> rusqlite::Result<T>,
{
    let meta = fs::metadata(db_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SQLITE_DB_BYTES {
        return None;
    }

    if let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) && let Ok(value) = query(&conn)
    {
        return Some(value);
    }

    // Fallback for WAL-mode SQLite DBs inside read-only sandbox directories
    // (where SQLite cannot create or map `-shm` writable).
    let base_scratch = scratch_dir?;
    let temp_dir = base_scratch.join(format!("corvid-ai-agents-db-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&temp_dir).ok()?;
    let _guard = TempDirGuard(temp_dir.clone());

    let db_copy = temp_dir.join("db.sqlite");
    fs::copy(db_path, &db_copy).ok()?;

    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_src = PathBuf::from(wal_os);
    if let Ok(wal_meta) = fs::metadata(&wal_src)
        && wal_meta.is_file()
        && wal_meta.len() <= MAX_SQLITE_WAL_BYTES
    {
        let wal_copy = temp_dir.join("db.sqlite-wal");
        let _ = fs::copy(&wal_src, &wal_copy);
    }

    let conn = Connection::open_with_flags(
        &db_copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let result = query(&conn).ok();
    drop(conn);
    result
}

pub fn detect_process_provider(proc: &TerminalProcessInfo) -> Option<&'static str> {
    let base = strip_exe_suffix(path_basename(&proc.executable));
    if let Some(provider) = match_agent_token(&base) {
        return Some(provider);
    }
    if matches!(base.as_str(), "node" | "bun" | "deno") {
        let script = proc.argv.iter().skip(1).find(|arg| !arg.starts_with('-'))?;
        return detect_js_wrapper_provider(script);
    }
    None
}

fn detect_js_wrapper_provider(script: &str) -> Option<&'static str> {
    let lower = script.replace('\\', "/").to_ascii_lowercase();
    if lower.contains("/@anthropic-ai/claude-code/") {
        return Some("claude");
    }
    if lower.contains("/@openai/codex/") {
        return Some("codex");
    }
    let name = strip_exe_suffix(path_basename(&lower));
    match_agent_token(&name)
}

fn match_agent_token(lower_no_exe: &str) -> Option<&'static str> {
    match lower_no_exe {
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "agy" | "antigravity" => Some("antigravity"),
        _ => None,
    }
}

#[allow(dead_code)]
pub fn is_shell_executable(exe: &str) -> bool {
    let base = strip_exe_suffix(path_basename(exe));
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "csh"
            | "tcsh"
            | "nu"
            | "cmd"
            | "powershell"
            | "pwsh"
    )
}

fn path_basename(raw: &str) -> &str {
    raw.rsplit(['/', '\\']).next().unwrap_or(raw)
}

fn strip_exe_suffix(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .map(str::to_owned)
        .unwrap_or(lower)
}

fn extract_flag_value(
    argv: &[String],
    exact_flags: &[&str],
    prefix_flags: &[&str],
) -> Option<String> {
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if exact_flags.contains(&arg.as_str()) {
            let value = iter.next()?;
            return valid_session_id(value).then(|| value.clone());
        }
        for prefix in prefix_flags {
            if let Some(value) = arg.strip_prefix(prefix) {
                return valid_session_id(value).then(|| value.to_owned());
            }
        }
    }
    None
}

fn extract_codex_resume_id(argv: &[String]) -> Option<String> {
    if let Some(id) = extract_flag_value(argv, &["--resume"], &["--resume="]) {
        return Some(id);
    }
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "resume" {
            for next in iter {
                if next == "--last" || next == "-l" || next == "--all" {
                    return None;
                }
                if next.starts_with('-') {
                    continue;
                }
                return valid_session_id(next).then(|| next.clone());
            }
            return None;
        }
    }
    None
}

fn is_absolute_path(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

pub(crate) fn normalize_path_for_match(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut decoded = if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let pct = percent_decode_utf8(path_part)?;
        if pct.len() >= 4
            && pct.starts_with('/')
            && pct.as_bytes()[1].is_ascii_alphabetic()
            && pct.as_bytes()[2] == b':'
            && (pct.as_bytes()[3] == b'/' || pct.as_bytes()[3] == b'\\')
        {
            pct[1..].to_owned()
        } else {
            pct
        }
    } else {
        trimmed.to_owned()
    };

    decoded = decoded.replace('\\', "/");
    let is_windows_drive = decoded.len() >= 3
        && decoded.as_bytes()[0].is_ascii_alphabetic()
        && decoded.as_bytes()[1] == b':'
        && decoded.as_bytes()[2] == b'/';

    while decoded.ends_with('/') {
        if decoded == "/" || (is_windows_drive && decoded.len() == 3) {
            break;
        }
        decoded.pop();
    }

    if is_windows_drive {
        decoded = decoded.to_ascii_lowercase();
    }
    (!decoded.is_empty()).then_some(decoded)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_digit(bytes[i + 1])?;
            let lo = hex_digit(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn default_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn default_scratch_dir() -> Option<PathBuf> {
    std::env::var_os("CORVID_PLUGIN_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(std::env::temp_dir()))
}

fn default_local_hostname() -> Option<String> {
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOSTNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_plugin_sdk::{
        ExecutionContextEntrySummary, HostConnection, HostInfo, ProgramPhase, ProgramStatusSummary,
        ProgramWaitKind, ReportedDirectorySummary, TerminalKey,
    };

    fn make_local_host(host_id: Uuid, epoch: Uuid) -> HostInfo {
        HostInfo {
            host_id,
            label: "local".to_owned(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }
    }

    fn make_remote_host(host_id: Uuid, epoch: Uuid) -> HostInfo {
        HostInfo {
            host_id,
            label: "remote-box".to_owned(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }
    }

    fn make_term(
        host_id: Uuid,
        epoch: Uuid,
        pane_id: Uuid,
        proc: Option<TerminalProcessInfo>,
        status: Option<(&str, &str)>,
        cwd: Option<&str>,
    ) -> TerminalInfo {
        TerminalInfo {
            key: TerminalKey {
                host_id,
                epoch,
                pane_id,
            },
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            terminal_id: Some(Uuid::new_v4()),
            workspace_label: None,
            pane_title: None,
            is_live: true,
            program_status: status.map(|(app, title)| ProgramStatusSummary {
                app: app.to_owned(),
                phase: ProgramPhase::Idle,
                wait_kind: ProgramWaitKind::Unspecified,
                progress: None,
                title: title.to_owned(),
                message: String::new(),
                osc_7501: true,
                session_id: None,
            }),
            program_resume: None,
            reported_directory: cwd.map(|path| ReportedDirectorySummary {
                host: None,
                path: path.to_owned(),
            }),
            execution_context: Vec::new(),
            user_vars: Vec::new(),
            program_status_observed_unix_ms: None,
            last_input_unix_ms: None,
            last_notification: None,
            process: proc,
        }
    }

    #[test]
    fn normalizes_file_uris_and_windows_paths() {
        assert_eq!(
            normalize_path_for_match("file:///home/user/my%20repo/").as_deref(),
            Some("/home/user/my repo")
        );
        assert_eq!(
            normalize_path_for_match("file://localhost/home/user/repo").as_deref(),
            Some("/home/user/repo")
        );
        assert_eq!(
            normalize_path_for_match("file:///C:/Users/Dev/My%20Repo/").as_deref(),
            Some("c:/users/dev/my repo")
        );
        assert_eq!(
            normalize_path_for_match(r"C:\Users\Dev\My Repo\").as_deref(),
            Some("c:/users/dev/my repo")
        );
        assert_eq!(normalize_path_for_match("file:///").as_deref(), Some("/"));
        assert_eq!(normalize_path_for_match("C:\\").as_deref(), Some("c:/"));
    }

    #[test]
    fn detects_agents_and_js_wrappers_and_shells() {
        let claude = TerminalProcessInfo {
            pid: 100,
            executable: "claude.exe".to_owned(),
            argv: vec!["claude.exe".to_owned()],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&claude), Some("claude"));

        let node_claude = TerminalProcessInfo {
            pid: 101,
            executable: "node".to_owned(),
            argv: vec![
                "node".to_owned(),
                "/opt/lib/node_modules/@anthropic-ai/claude-code/cli.js".to_owned(),
            ],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&node_claude), Some("claude"));

        let node_codex = TerminalProcessInfo {
            pid: 102,
            executable: "bun".to_owned(),
            argv: vec![
                "bun".to_owned(),
                "/opt/lib/node_modules/@openai/codex/bin/codex.js".to_owned(),
            ],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&node_codex), Some("codex"));

        let agy = TerminalProcessInfo {
            pid: 103,
            executable: "agy".to_owned(),
            argv: vec!["agy".to_owned()],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&agy), Some("antigravity"));

        assert!(is_shell_executable("bash"));
        assert!(is_shell_executable("pwsh.exe"));
        assert!(!is_shell_executable("claude"));
    }

    #[test]
    fn claude_session_file_pid_mismatch_argv_dedup_and_clear() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let scratch = temp.path().join("scratch");
        let sessions_dir = home.join(".claude").join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        fs::write(
            sessions_dir.join("4242.json"),
            r#"{"pid":4242,"sessionId":"ses_claude_42","cwd":"/work/app"}"#,
        )
        .unwrap();
        fs::write(
            sessions_dir.join("4243.json"),
            r#"{"pid":9999,"sessionId":"ses_wrong_pid","cwd":"/work/app"}"#,
        )
        .unwrap();

        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::with_paths(Some(home), Some(scratch), None);
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane = Uuid::new_v4();

        let host_ev = HubEvent::HostStateChanged(make_local_host(host, epoch));
        let term = make_term(
            host,
            epoch,
            pane,
            Some(TerminalProcessInfo {
                pid: 4242,
                executable: "claude".to_owned(),
                argv: vec!["claude".to_owned()],
                cwd: Some("/work/fallback".to_owned()),
            }),
            Some(("claude", "Working")),
            None,
        );
        let events = vec![host_ev, HubEvent::TerminalUpserted(term.clone())];
        engine.apply_hub_events_with_catalog(&events, &catalog, 1_000);
        let actions = tracker.plan_updates(&events, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.host_id, Some(host));
                assert_eq!(req.argv, vec!["claude", "--resume", "ses_claude_42"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/app"));
                assert!(req.cwd_required);
                assert_eq!(req.owner_pid, Some(4242));
            }
            _ => panic!("expected Register action"),
        }
        tracker.commit_action(&actions[0]);

        // Same event deduplicates to no action.
        assert!(
            tracker
                .plan_updates(&[HubEvent::TerminalUpserted(term)], &engine, &catalog)
                .is_empty()
        );

        // PID mismatch rejects session file; argv fallback kicks in.
        let pane2 = Uuid::new_v4();
        let term2 = make_term(
            host,
            epoch,
            pane2,
            Some(TerminalProcessInfo {
                pid: 4243,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "ses_argv".to_owned(),
                ],
                cwd: Some("/work/argv".to_owned()),
            }),
            Some(("claude", "Working")),
            None,
        );
        let ev2 = vec![HubEvent::TerminalUpserted(term2)];
        engine.apply_hub_events_with_catalog(&ev2, &catalog, 2_000);
        let actions2 = tracker.plan_updates(&ev2, &engine, &catalog);
        assert_eq!(actions2.len(), 1);
        match &actions2[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["claude", "--resume", "ses_argv"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/argv"));
            }
            _ => panic!("expected Register action"),
        }

        // Returning to shell with no program_status emits Clear.
        let shell_term = make_term(
            host,
            epoch,
            pane,
            Some(TerminalProcessInfo {
                pid: 1000,
                executable: "zsh".to_owned(),
                argv: vec!["-zsh".to_owned()],
                cwd: Some("/work/app".to_owned()),
            }),
            None,
            None,
        );
        let clear_ev = vec![HubEvent::TerminalUpserted(shell_term)];
        engine.apply_hub_events_with_catalog(&clear_ev, &catalog, 3_000);
        let clear_actions = tracker.plan_updates(&clear_ev, &engine, &catalog);
        assert_eq!(clear_actions.len(), 1);
        assert!(matches!(clear_actions[0], PaneResumeAction::Clear(_)));
        tracker.commit_action(&clear_actions[0]);
        assert!(
            tracker
                .plan_updates(&clear_ev, &engine, &catalog)
                .is_empty()
        );
    }

    #[test]
    fn antigravity_strict_mode_matches_unique_row_and_rejects_ambiguity_and_wal_ro() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let scratch = temp.path().join("scratch");
        let agy_dir = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        let db_path = agy_dir.join("conversation_summaries.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE conversation_summaries (
                     conversation_id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     workspace_uris TEXT NOT NULL,
                     non_top_level INTEGER NOT NULL DEFAULT 0,
                     killed INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO conversation_summaries VALUES
                     ('conv-unique', 'Unique Chat', '[\"file:///work/my%20repo\"]', 0, 0),
                     ('conv-unique-sub', 'Unique Chat', '[\"file:///work/my%20repo\"]', 1, 0),
                     ('conv-unique-dead', 'Unique Chat', '[\"file:///work/my%20repo\"]', 0, 1),
                     ('conv-dup-1', 'Dup Chat', '[\"file:///work/my%20repo\"]', 0, 0),
                     ('conv-dup-2', 'Dup Chat', '[\"file:///work/my%20repo\"]', 0, 0),
                     ('conv-win', 'Win Chat', '[\"file:///C:/Users/Dev/My%20Repo\"]', 0, 0);",
            )
            .unwrap();
        }

        // Make DB files and dir read-only on Unix to exercise the WAL copy fallback.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444));
            let _ = fs::set_permissions(&agy_dir, fs::Permissions::from_mode(0o555));
        }

        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::with_paths(Some(home), Some(scratch.clone()), None);
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();

        let host_ev = HubEvent::HostStateChanged(make_local_host(host, epoch));
        engine.apply_hub_events_with_catalog(&[host_ev], &catalog, 1_000);

        // 1. Unique match registers `agy --resume conv-unique`.
        let pane_unique = Uuid::new_v4();
        let ev_unique = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_unique,
            Some(TerminalProcessInfo {
                pid: 500,
                executable: "agy".to_owned(),
                argv: vec!["agy".to_owned()],
                cwd: Some("/work/my repo".to_owned()),
            }),
            Some(("agy", "Unique Chat")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_unique, &catalog, 1_001);
        let actions = tracker.plan_updates(&ev_unique, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["agy", "--resume", "conv-unique"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/my repo"));
            }
            _ => panic!("expected Register action"),
        }

        // 2. Ambiguous match returns None (strict mode: no `-c` fallback).
        let pane_dup = Uuid::new_v4();
        let ev_dup = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_dup,
            Some(TerminalProcessInfo {
                pid: 501,
                executable: "agy".to_owned(),
                argv: vec!["agy".to_owned()],
                cwd: Some("/work/my repo".to_owned()),
            }),
            Some(("agy", "Dup Chat")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_dup, &catalog, 1_002);
        assert!(tracker.plan_updates(&ev_dup, &engine, &catalog).is_empty());

        // 3. Explicit --conversation flag resolves without DB lookup.
        let pane_flag = Uuid::new_v4();
        let ev_flag = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_flag,
            Some(TerminalProcessInfo {
                pid: 502,
                executable: "agy".to_owned(),
                argv: vec![
                    "agy".to_owned(),
                    "--conversation".to_owned(),
                    "conv-flag-1".to_owned(),
                ],
                cwd: Some("/work/other".to_owned()),
            }),
            Some(("agy", "")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_flag, &catalog, 1_003);
        let flag_actions = tracker.plan_updates(&ev_flag, &engine, &catalog);
        assert_eq!(flag_actions.len(), 1);
        match &flag_actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["agy", "--resume", "conv-flag-1"]);
            }
            _ => panic!("expected Register action"),
        }

        // 4. Windows file:///C:/ URI matches case-insensitively.
        assert_eq!(
            lookup_antigravity_unique_conversation(
                &db_path,
                Some(&scratch),
                "Win Chat",
                r"C:\Users\dev\my repo",
            )
            .as_deref(),
            Some("conv-win")
        );

        // Ensure temp scratch subdirs are cleaned up.
        let leftover: Vec<_> = fs::read_dir(&scratch).unwrap().collect();
        assert!(leftover.is_empty(), "temp sqlite copies should be cleaned");

        // Restore write permission so tempdir cleanup succeeds.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&agy_dir, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn codex_picks_highest_state_db_and_ignores_resume_last() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let scratch = temp.path().join("scratch");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        // Older state_4.sqlite should be ignored in favor of state_5.sqlite.
        {
            let conn = Connection::open(codex_dir.join("state_4.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO threads VALUES ('old-thread', '/work/codex', 'Codex Task', 0);",
            )
            .unwrap();
        }
        {
            let conn = Connection::open(codex_dir.join("state_5.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO threads VALUES
                     ('thr-new', '/work/codex', 'Codex Task', 0),
                     ('thr-arch', '/work/codex', 'Codex Task', 1),
                     ('thr-dup-1', '/work/codex', 'Ambiguous', 0),
                     ('thr-dup-2', '/work/codex', 'Ambiguous', 0);",
            )
            .unwrap();
        }

        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::with_paths(Some(home), Some(scratch), None);
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        engine.apply_hub_events_with_catalog(
            &[HubEvent::HostStateChanged(make_local_host(host, epoch))],
            &catalog,
            1_000,
        );

        // Highest state DB unique match registers `codex resume thr-new`.
        let pane1 = Uuid::new_v4();
        let ev1 = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane1,
            Some(TerminalProcessInfo {
                pid: 600,
                executable: "codex".to_owned(),
                argv: vec!["codex".to_owned()],
                cwd: Some("/work/codex".to_owned()),
            }),
            Some(("codex", "Codex Task")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev1, &catalog, 1_001);
        let actions = tracker.plan_updates(&ev1, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["codex", "resume", "thr-new"]);
            }
            _ => panic!("expected Register action"),
        }

        // Ambiguous match leaves native OSC 7577 fallback untouched.
        let pane2 = Uuid::new_v4();
        let ev2 = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane2,
            Some(TerminalProcessInfo {
                pid: 601,
                executable: "codex".to_owned(),
                argv: vec!["codex".to_owned()],
                cwd: Some("/work/codex".to_owned()),
            }),
            Some(("codex", "Ambiguous")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev2, &catalog, 1_002);
        assert!(tracker.plan_updates(&ev2, &engine, &catalog).is_empty());

        // `codex resume --last` does not parse `--last` as an id.
        assert_eq!(
            extract_codex_resume_id(&["codex".into(), "resume".into(), "--last".into()]),
            None
        );
        assert_eq!(
            extract_codex_resume_id(&[
                "codex".into(),
                "resume".into(),
                "--full-auto".into(),
                "thr-explicit".into()
            ])
            .as_deref(),
            Some("thr-explicit")
        );
    }

    #[test]
    fn remote_host_skips_local_fs_and_child_tool_keeps_registration() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let scratch = temp.path().join("scratch");
        let sessions_dir = home.join(".claude").join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(
            sessions_dir.join("777.json"),
            r#"{"pid":777,"sessionId":"local_only_session","cwd":"/local"}"#,
        )
        .unwrap();

        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::with_paths(
            Some(home),
            Some(scratch),
            Some("my-workstation".to_owned()),
        );

        let remote_host = Uuid::new_v4();
        let remote_epoch = Uuid::new_v4();
        let remote_pane = Uuid::new_v4();
        engine.apply_hub_events_with_catalog(
            &[HubEvent::HostStateChanged(make_remote_host(
                remote_host,
                remote_epoch,
            ))],
            &catalog,
            1_000,
        );

        // Remote host must NOT read local 777.json.
        let remote_ev = vec![HubEvent::TerminalUpserted(make_term(
            remote_host,
            remote_epoch,
            remote_pane,
            Some(TerminalProcessInfo {
                pid: 777,
                executable: "claude".to_owned(),
                argv: vec!["claude".to_owned()],
                cwd: Some("/remote".to_owned()),
            }),
            Some(("claude", "Remote")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&remote_ev, &catalog, 1_001);
        assert!(
            tracker
                .plan_updates(&remote_ev, &engine, &catalog)
                .is_empty()
        );

        // Remote host STILL supports in-band argv resolution.
        let remote_argv_ev = vec![HubEvent::TerminalUpserted(make_term(
            remote_host,
            remote_epoch,
            remote_pane,
            Some(TerminalProcessInfo {
                pid: 778,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "remote_ses".to_owned(),
                ],
                cwd: Some("/remote".to_owned()),
            }),
            Some(("claude", "Remote")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&remote_argv_ev, &catalog, 1_002);
        let actions = tracker.plan_updates(&remote_argv_ev, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["claude", "--resume", "remote_ses"]);
            }
            _ => panic!("expected Register action"),
        }
        tracker.commit_action(&actions[0]);

        // Nested remote (ssh) execution context skips tracking.
        let ssh_pane = Uuid::new_v4();
        let mut ssh_term = make_term(
            remote_host,
            remote_epoch,
            ssh_pane,
            Some(TerminalProcessInfo {
                pid: 779,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "ssh_ses".to_owned(),
                ],
                cwd: Some("/ssh".to_owned()),
            }),
            Some(("claude", "SSH")),
            None,
        );
        ssh_term.execution_context = vec![ExecutionContextEntrySummary {
            id: "ssh-1".to_owned(),
            kind: "ssh".to_owned(),
            user: Some("alice".to_owned()),
            host: Some("other-box".to_owned()),
            container: None,
        }];
        let ssh_ev = vec![HubEvent::TerminalUpserted(ssh_term)];
        engine.apply_hub_events_with_catalog(&ssh_ev, &catalog, 1_003);
        assert!(tracker.plan_updates(&ssh_ev, &engine, &catalog).is_empty());

        // Child tool (`git`) while program_status still reports `claude` keeps registration
        // and does NOT overwrite owner_pid with git's PID.
        let git_ev = vec![HubEvent::TerminalUpserted(make_term(
            remote_host,
            remote_epoch,
            remote_pane,
            Some(TerminalProcessInfo {
                pid: 9999,
                executable: "git".to_owned(),
                argv: vec!["git".to_owned(), "status".to_owned()],
                cwd: Some("/remote".to_owned()),
            }),
            Some(("claude", "Remote")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&git_ev, &catalog, 1_004);
        assert!(tracker.plan_updates(&git_ev, &engine, &catalog).is_empty());
        assert_eq!(
            tracker
                .registered
                .get(&(remote_host, remote_epoch, remote_pane))
                .and_then(|r| r.owner_pid),
            Some(778)
        );
    }
}
