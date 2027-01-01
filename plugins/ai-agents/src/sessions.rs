use std::collections::{BTreeMap, BTreeSet};

use corvid_plugin_sdk::{
    ExecutionContextEntrySummary, ProgramResumeSummary, ReportedDirectorySummary, TerminalInfo,
    UserVarSummary,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::providers::{ProviderCatalog, ProviderId, valid_session_id};

pub const SAVED_SESSIONS_STORAGE_KEY: &str = "saved_sessions.v1";

const SAVED_SESSIONS_SCHEMA_VERSION: u32 = 1;
const MAX_SAVED_SESSIONS: usize = 256;
const MAX_CWD_BYTES: usize = 4096;
const MAX_TITLE_BYTES: usize = 256;
const MAX_CLEAN_TITLE_BYTES: usize = 1024;

fn clean_title(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars().filter(|ch| {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }) {
        if out.len() + ch.len_utf8() > MAX_CLEAN_TITLE_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSessionRecord {
    pub host_id: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub last_epoch: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_title: Option<String>,
    pub provider_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub verified: bool,
    pub updated_unix_secs: u64,
}

impl SavedSessionRecord {
    pub fn summary(&self, catalog: &ProviderCatalog) -> Option<ProgramResumeSummary> {
        if !self.verified || !valid_session_id(&self.session_id) {
            return None;
        }
        let provider_id = ProviderId::parse(&self.provider_id)?;
        if !catalog.supports_resume(&provider_id) {
            return None;
        }
        let program = catalog
            .launch_program(&provider_id)
            .unwrap_or(provider_id.as_str());
        let program = sanitize_bounded_display(program, 128);
        if program.is_empty() {
            return None;
        }
        let cwd = self
            .cwd
            .as_deref()
            .map(|path| sanitize_bounded_display(path, 1024))
            .filter(|path| !path.is_empty());
        Some(ProgramResumeSummary {
            program,
            cwd,
            reported_unix_secs: self.updated_unix_secs,
            arg_count: 0,
            osc_7577: false,
            source_plugin_id: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct StoredSavedSessions {
    schema_version: u32,
    #[serde(default)]
    sessions: Vec<SavedSessionRecord>,
}

/// Plugin-owned store for Tier 1 AI-agent `SavedSession` metadata observed
/// from `OSC 7501` (`session=`) and `OSC 1337;SetUserVar` (`corvid_session_id`,
/// `agent_session_id`, `corvid_provider_id`).
#[derive(Default)]
pub struct SavedSessionStore {
    records: BTreeMap<(Uuid, Uuid), SavedSessionRecord>,
    live_pane_providers: BTreeMap<(Uuid, Uuid), ProviderId>,
    live_osc7577_panes: BTreeSet<(Uuid, Uuid)>,
    dirty: bool,
}

impl SavedSessionStore {
    pub fn load_json_bytes(&mut self, bytes: &[u8]) -> bool {
        let Ok(stored) = serde_json::from_slice::<StoredSavedSessions>(bytes) else {
            return false;
        };
        if stored.schema_version != SAVED_SESSIONS_SCHEMA_VERSION {
            return false;
        }
        let mut loaded = BTreeMap::new();
        for mut record in stored.sessions {
            if !valid_persisted_record(&record) {
                continue;
            }
            record.pane_title = record
                .pane_title
                .as_deref()
                .map(|title| sanitize_bounded_display(title, MAX_TITLE_BYTES))
                .filter(|title| !title.is_empty());
            loaded.insert((record.host_id, record.pane_id), record);
        }
        while loaded.len() > MAX_SAVED_SESSIONS {
            let Some(oldest_key) = loaded
                .iter()
                .min_by_key(|(key, rec)| (rec.updated_unix_secs, *key))
                .map(|(key, _)| *key)
            else {
                break;
            };
            loaded.remove(&oldest_key);
        }
        self.records = loaded;
        self.dirty = false;
        true
    }

    pub fn encode_json_bytes(&self) -> Option<Vec<u8>> {
        let envelope = StoredSavedSessions {
            schema_version: SAVED_SESSIONS_SCHEMA_VERSION,
            sessions: self.records.values().cloned().collect(),
        };
        serde_json::to_vec(&envelope).ok()
    }

    pub fn take_dirty_json_bytes(&mut self) -> Option<Vec<u8>> {
        if !self.dirty {
            return None;
        }
        let bytes = self.encode_json_bytes()?;
        self.dirty = false;
        Some(bytes)
    }

    pub fn get(&self, host_id: Uuid, pane_id: Uuid) -> Option<&SavedSessionRecord> {
        self.records.get(&(host_id, pane_id))
    }

    pub fn all(&self, host_id: Option<Uuid>) -> Vec<SavedSessionRecord> {
        let mut sessions: Vec<SavedSessionRecord> = self
            .records
            .values()
            .filter(|rec| host_id.is_none_or(|filter| rec.host_id == filter))
            .cloned()
            .collect();
        sessions.sort_by(|a, b| {
            a.host_id
                .cmp(&b.host_id)
                .then_with(|| a.workspace_id.cmp(&b.workspace_id))
                .then_with(|| a.tab_id.cmp(&b.tab_id))
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        sessions
    }

    pub fn forget(&mut self, host_id: Uuid, pane_id: Uuid) -> bool {
        let removed = self.records.remove(&(host_id, pane_id)).is_some();
        if removed {
            self.dirty = true;
        }
        removed
    }

    pub fn observe_terminal_removed(&mut self, host_id: Uuid, pane_id: Uuid) {
        let key = (host_id, pane_id);
        self.live_pane_providers.remove(&key);
        self.live_osc7577_panes.remove(&key);
    }

    pub fn observe_terminal(
        &mut self,
        term: &TerminalInfo,
        host_label: Option<&str>,
        catalog: &ProviderCatalog,
        now_unix_secs: u64,
    ) -> bool {
        let pane_key = (term.key.host_id, term.key.pane_id);
        let bounded_title = term
            .pane_title
            .as_deref()
            .map(|title| sanitize_bounded_display(title, MAX_TITLE_BYTES))
            .filter(|title| !title.is_empty());

        if !term.is_live {
            if let Some(existing) = self.records.get_mut(&pane_key)
                && (existing.workspace_id != term.workspace_id
                    || existing.tab_id != term.tab_id
                    || existing.last_epoch != term.key.epoch
                    || existing.pane_title != bounded_title)
            {
                existing.workspace_id = term.workspace_id;
                existing.tab_id = term.tab_id;
                existing.last_epoch = term.key.epoch;
                existing.pane_title = bounded_title;
                self.dirty = true;
                return true;
            }
            return false;
        }

        let mut changed = false;
        let nested_remote = is_nested_remote(&term.execution_context, host_label);

        if let Some(status) = &term.program_status
            && !status.app.trim().is_empty()
            && let Some(pid) = catalog.resolve_osc_app(&status.app)
            && pid.as_str() != ProviderId::TERMINAL
        {
            self.live_pane_providers.insert(pane_key, pid);
        }

        let live_cwd = valid_reported_cwd(term.reported_directory.as_ref());

        if let Some((session_var, explicit_provider)) = extract_session_user_vars(&term.user_vars)
            && !nested_remote
        {
            match session_var {
                None => {
                    if let Some(existing) = self.records.get_mut(&pane_key)
                        && existing.verified
                    {
                        existing.verified = false;
                        existing.updated_unix_secs = now_unix_secs;
                        self.dirty = true;
                        changed = true;
                    }
                }
                Some(session_id) if valid_session_id(session_id) => {
                    let provider_id = explicit_provider
                        .filter(|raw| !raw.trim().is_empty())
                        .and_then(|raw| catalog.resolve_osc_app(raw))
                        .filter(|pid| pid.as_str() != ProviderId::TERMINAL)
                        .or_else(|| self.live_pane_providers.get(&pane_key).cloned());
                    if let Some(pid) = provider_id
                        && catalog.contains_id(&pid)
                    {
                        self.live_pane_providers.insert(pane_key, pid.clone());
                        changed |= self.upsert_verified(
                            term,
                            bounded_title.clone(),
                            &pid,
                            session_id,
                            live_cwd,
                            now_unix_secs,
                        );
                    }
                }
                Some(_) => {}
            }
        }

        if let Some(status) = &term.program_status
            && status.osc_7501
            && !nested_remote
            && let Some(session_id) = status
                .session_id
                .as_deref()
                .filter(|sid| valid_session_id(sid))
        {
            let provider_id = (!status.app.trim().is_empty())
                .then(|| catalog.resolve_osc_app(&status.app))
                .flatten()
                .filter(|pid| pid.as_str() != ProviderId::TERMINAL)
                .or_else(|| self.live_pane_providers.get(&pane_key).cloned());
            if let Some(pid) = provider_id
                && catalog.contains_id(&pid)
            {
                self.live_pane_providers.insert(pane_key, pid.clone());
                changed |= self.upsert_verified(
                    term,
                    bounded_title.clone(),
                    &pid,
                    session_id,
                    live_cwd,
                    now_unix_secs,
                );
            }
        }

        if !nested_remote
            && let Some(cwd) = live_cwd
            && let Some(existing) = self.records.get_mut(&pane_key)
            && existing.verified
            && existing.cwd.as_deref() != Some(cwd)
        {
            existing.cwd = Some(cwd.to_owned());
            existing.updated_unix_secs = now_unix_secs;
            self.dirty = true;
            changed = true;
        }

        if let Some(existing) = self.records.get_mut(&pane_key)
            && (existing.workspace_id != term.workspace_id
                || existing.tab_id != term.tab_id
                || existing.last_epoch != term.key.epoch
                || existing.pane_title != bounded_title)
        {
            existing.workspace_id = term.workspace_id;
            existing.tab_id = term.tab_id;
            existing.last_epoch = term.key.epoch;
            existing.pane_title = bounded_title;
            self.dirty = true;
            changed = true;
        }

        let has_7577 = term
            .program_resume
            .as_ref()
            .is_some_and(|resume| resume.osc_7577);
        if has_7577 {
            self.live_osc7577_panes.insert(pane_key);
        } else if term.program_resume.is_none()
            && self.live_osc7577_panes.remove(&pane_key)
            && self.records.remove(&pane_key).is_some()
        {
            self.dirty = true;
            changed = true;
        }

        while self.records.len() > MAX_SAVED_SESSIONS {
            let Some(oldest_key) = self
                .records
                .iter()
                .min_by_key(|(key, rec)| (rec.updated_unix_secs, *key))
                .map(|(key, _)| *key)
            else {
                break;
            };
            self.records.remove(&oldest_key);
            self.dirty = true;
        }

        changed
    }

    fn upsert_verified(
        &mut self,
        term: &TerminalInfo,
        pane_title: Option<String>,
        provider_id: &ProviderId,
        session_id: &str,
        live_cwd: Option<&str>,
        now_unix_secs: u64,
    ) -> bool {
        let pane_key = (term.key.host_id, term.key.pane_id);
        let preserved_cwd = self
            .records
            .get(&pane_key)
            .and_then(|existing| existing.cwd.clone());
        let cwd = live_cwd.map(str::to_owned).or(preserved_cwd);
        let next = SavedSessionRecord {
            host_id: term.key.host_id,
            workspace_id: term.workspace_id,
            tab_id: term.tab_id,
            pane_id: term.key.pane_id,
            last_epoch: term.key.epoch,
            pane_title,
            provider_id: provider_id.as_str().to_owned(),
            session_id: session_id.to_owned(),
            cwd,
            verified: true,
            updated_unix_secs: now_unix_secs,
        };
        if let Some(prev) = self.records.get(&pane_key)
            && prev.workspace_id == next.workspace_id
            && prev.tab_id == next.tab_id
            && prev.last_epoch == next.last_epoch
            && prev.pane_title == next.pane_title
            && prev.provider_id == next.provider_id
            && prev.session_id == next.session_id
            && prev.cwd == next.cwd
            && prev.verified == next.verified
        {
            return false;
        }
        self.records.insert(pane_key, next);
        self.dirty = true;
        true
    }
}

fn valid_persisted_record(record: &SavedSessionRecord) -> bool {
    ProviderId::parse(&record.provider_id).is_some()
        && valid_session_id(&record.session_id)
        && record.cwd.as_deref().is_none_or(|cwd| {
            !cwd.is_empty()
                && cwd.len() <= MAX_CWD_BYTES
                && !cwd.contains('\0')
                && is_absolute_path(cwd)
        })
}

pub(crate) fn is_nested_remote(
    context: &[ExecutionContextEntrySummary],
    local_host: Option<&str>,
) -> bool {
    context.iter().any(|entry| {
        entry
            .container
            .as_deref()
            .is_some_and(|container| !container.is_empty())
            || entry.host.as_deref().is_some_and(|host| {
                !host.is_empty() && local_host.is_none_or(|local| !host.eq_ignore_ascii_case(local))
            })
            || matches!(
                entry.kind.to_ascii_lowercase().as_str(),
                "ssh" | "container" | "remote" | "vm"
            )
    })
}

fn extract_session_user_vars(vars: &[UserVarSummary]) -> Option<(Option<&str>, Option<&str>)> {
    let mut primary_session = None;
    let mut fallback_session = None;
    let mut provider = None;
    for var in vars {
        if var.key.eq_ignore_ascii_case("corvid_session_id") {
            primary_session = Some(var.value.trim());
        } else if var.key.eq_ignore_ascii_case("agent_session_id") {
            fallback_session = Some(var.value.trim());
        } else if var.key.eq_ignore_ascii_case("corvid_provider_id") {
            provider = Some(var.value.trim());
        }
    }
    let session = primary_session.or(fallback_session)?;
    let session = (!session.is_empty()).then_some(session);
    Some((session, provider))
}

pub(crate) fn valid_reported_cwd(dir: Option<&ReportedDirectorySummary>) -> Option<&str> {
    let path = dir.map(|d| d.path.as_str())?;
    if path.is_empty()
        || path.len() > MAX_CWD_BYTES
        || path.contains('\0')
        || !is_absolute_path(path)
    {
        return None;
    }
    Some(path)
}

fn is_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

pub(crate) fn sanitize_bounded_display(value: &str, max_bytes: usize) -> String {
    let cleaned = clean_title(value);
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind, TerminalKey};

    use super::*;
    use crate::providers::ProviderCatalogEntry;

    #[allow(clippy::too_many_arguments)]
    fn live_term(
        host_id: Uuid,
        epoch: Uuid,
        pane_id: Uuid,
        app: Option<&str>,
        osc_7501: bool,
        session_id: Option<&str>,
        user_vars: Vec<(&str, &str)>,
        cwd: Option<&str>,
        context: Vec<ExecutionContextEntrySummary>,
        osc_7577: bool,
    ) -> TerminalInfo {
        TerminalInfo {
            key: TerminalKey {
                host_id,
                epoch,
                pane_id,
            },
            workspace_id: Uuid::from_u128(10),
            tab_id: Uuid::from_u128(20),
            terminal_id: Some(Uuid::from_u128(30)),
            workspace_label: None,
            pane_title: Some("Pane".into()),
            is_live: true,
            program_status: app.map(|app| ProgramStatusSummary {
                phase: ProgramPhase::Working,
                wait_kind: ProgramWaitKind::Unspecified,
                progress: None,
                app: app.to_owned(),
                title: String::new(),
                message: String::new(),
                osc_7501,
                session_id: session_id.map(str::to_owned),
            }),
            program_resume: osc_7577.then(|| ProgramResumeSummary {
                program: "claude".into(),
                cwd: cwd.map(str::to_owned),
                reported_unix_secs: 1_700_000_000,
                arg_count: 3,
                osc_7577: true,
                source_plugin_id: None,
            }),
            program_status_observed_unix_ms: None,
            last_input_unix_ms: None,
            last_notification: None,
            process: None,
            reported_directory: cwd.map(|path| ReportedDirectorySummary {
                host: None,
                path: path.to_owned(),
            }),
            execution_context: context,
            user_vars: user_vars
                .into_iter()
                .map(|(k, v)| UserVarSummary {
                    key: k.to_owned(),
                    value: v.to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn order_independent_osc7501_and_user_var_capture_and_unverify() {
        let catalog = ProviderCatalog::default();
        let mut store = SavedSessionStore::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane_a = Uuid::new_v4();
        let pane_b = Uuid::new_v4();
        let pane_c = Uuid::new_v4();

        // Order A: OSC 7501 app=claude arrives before SetUserVar corvid_session_id.
        let term_a1 = live_term(
            host,
            epoch,
            pane_a,
            Some("claude"),
            true,
            None,
            vec![],
            Some("/work/a"),
            vec![],
            false,
        );
        assert!(!store.observe_terminal(&term_a1, Some("local"), &catalog, 100));
        let term_a2 = live_term(
            host,
            epoch,
            pane_a,
            Some("claude"),
            true,
            None,
            vec![("corvid_session_id", "ses_order_a")],
            Some("/work/a"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&term_a2, Some("local"), &catalog, 101));
        let rec_a = store.get(host, pane_a).unwrap();
        assert_eq!(rec_a.provider_id, "claude");
        assert_eq!(rec_a.session_id, "ses_order_a");
        assert_eq!(rec_a.cwd.as_deref(), Some("/work/a"));
        assert!(rec_a.verified);

        // Order B: SetUserVar corvid_session_id arrives before OSC 7501 app=codex.
        let term_b1 = live_term(
            host,
            epoch,
            pane_b,
            None,
            false,
            None,
            vec![("corvid_session_id", "ses_order_b")],
            Some("/work/b"),
            vec![],
            false,
        );
        assert!(!store.observe_terminal(&term_b1, Some("local"), &catalog, 102));
        let term_b2 = live_term(
            host,
            epoch,
            pane_b,
            Some("codex"),
            true,
            None,
            vec![("corvid_session_id", "ses_order_b")],
            Some("/work/b"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&term_b2, Some("local"), &catalog, 103));
        let rec_b = store.get(host, pane_b).unwrap();
        assert_eq!(rec_b.provider_id, "codex");
        assert_eq!(rec_b.session_id, "ses_order_b");
        assert!(rec_b.verified);

        // Explicit corvid_provider_id + agent_session_id fallback works without prior OSC 7501.
        let term_c = live_term(
            host,
            epoch,
            pane_c,
            None,
            false,
            None,
            vec![
                ("corvid_provider_id", "claude"),
                ("agent_session_id", "ses_fallback_c"),
            ],
            Some("/work/c"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&term_c, Some("local"), &catalog, 104));
        assert_eq!(
            store.get(host, pane_c).unwrap().session_id,
            "ses_fallback_c"
        );

        // Empty SetUserVar invalidates existing verified session.
        let term_a_clear = live_term(
            host,
            epoch,
            pane_a,
            Some("claude"),
            true,
            None,
            vec![("corvid_session_id", "")],
            Some("/work/a"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&term_a_clear, Some("local"), &catalog, 105));
        let rec_a = store.get(host, pane_a).unwrap();
        assert!(!rec_a.verified);
        assert!(rec_a.summary(&catalog).is_none());
    }

    #[test]
    fn osc7501_session_nested_remote_blocking_custom_provider_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let entry = ProviderCatalogEntry {
            id: ProviderId::parse("aider").unwrap(),
            display_name: "Aider".to_owned(),
            osc_app_names: vec!["aider".to_owned()],
            command_names: vec!["aider".to_owned()],
            launchable: true,
            icon_hint: None,
            accent_color: None,
            launch_args: Vec::new(),
            resume_args: vec!["--restore".to_owned(), "{session_id}".to_owned()],
            prompt_args: Vec::new(),
            mcp_args: Vec::new(),
        };
        std::fs::write(
            dir.path().join("aider.json"),
            serde_json::to_vec(&entry).unwrap(),
        )
        .unwrap();
        let catalog = ProviderCatalog::load_from_dir(dir.path());

        let mut store = SavedSessionStore::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane = Uuid::new_v4();

        // Non-7501 ProgramStatus must NOT persist a SavedSession even if session_id is present.
        let non_7501 = live_term(
            host,
            epoch,
            pane,
            Some("aider"),
            false,
            Some("ses_ignored"),
            vec![],
            Some("/work/aider"),
            vec![],
            false,
        );
        assert!(!store.observe_terminal(&non_7501, Some("local"), &catalog, 200));
        assert!(store.get(host, pane).is_none());

        // Verified OSC 7501 ProgramStatus persists custom provider + CWD.
        let valid_7501 = live_term(
            host,
            epoch,
            pane,
            Some("aider"),
            true,
            Some("ses_aider_1"),
            vec![],
            Some("/work/aider"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&valid_7501, Some("local"), &catalog, 201));

        // CWD refresh from subsequent reported_directory updates persisted CWD.
        let updated_cwd = live_term(
            host,
            epoch,
            pane,
            Some("aider"),
            true,
            Some("ses_aider_1"),
            vec![],
            Some("/work/aider-next"),
            vec![],
            false,
        );
        assert!(store.observe_terminal(&updated_cwd, Some("local"), &catalog, 202));
        assert_eq!(
            store.get(host, pane).unwrap().cwd.as_deref(),
            Some("/work/aider-next")
        );

        // Nested remote ExecutionContext blocks OSC 7501, SetUserVar, and CWD mutations.
        let remote_ssh = live_term(
            host,
            epoch,
            pane,
            Some("codex"),
            true,
            Some("ses_remote_ssh"),
            vec![("corvid_session_id", "ses_remote_var")],
            Some("/remote/path"),
            vec![ExecutionContextEntrySummary {
                id: "ssh-1".into(),
                kind: "ssh".into(),
                user: Some("alice".into()),
                host: Some("remote-box".into()),
                container: None,
            }],
            false,
        );
        assert!(!store.observe_terminal(&remote_ssh, Some("local"), &catalog, 203));
        let rec = store.get(host, pane).unwrap();
        assert_eq!(rec.provider_id, "aider");
        assert_eq!(rec.session_id, "ses_aider_1");
        assert_eq!(rec.cwd.as_deref(), Some("/work/aider-next"));

        // Persistence roundtrip via take_dirty_json_bytes -> load_json_bytes.
        let bytes = store
            .take_dirty_json_bytes()
            .expect("store should be dirty");
        assert!(store.take_dirty_json_bytes().is_none());
        let mut reloaded = SavedSessionStore::default();
        assert!(reloaded.load_json_bytes(&bytes));
        assert_eq!(reloaded.get(host, pane), store.get(host, pane));
        assert!(!reloaded.load_json_bytes(b"{not json"));
    }

    #[test]
    fn live_osc7577_clear_deletes_saved_session_while_terminal_removed_preserves_it() {
        let catalog = ProviderCatalog::default();
        let mut store = SavedSessionStore::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane_cleared = Uuid::new_v4();
        let pane_restarted = Uuid::new_v4();

        assert!(store.observe_terminal(
            &live_term(
                host,
                epoch,
                pane_cleared,
                Some("claude"),
                true,
                Some("ses_cleared"),
                vec![],
                Some("/work/c"),
                vec![],
                true,
            ),
            Some("local"),
            &catalog,
            300,
        ));
        assert!(store.observe_terminal(
            &live_term(
                host,
                epoch,
                pane_restarted,
                Some("codex"),
                true,
                Some("ses_restarted"),
                vec![],
                Some("/work/r"),
                vec![],
                false,
            ),
            Some("local"),
            &catalog,
            300,
        ));

        // Live OSC 7577 clear=1 (osc_7577: true -> None on live pane) removes plugin SavedSession too.
        let mut cleared_term = live_term(
            host,
            epoch,
            pane_cleared,
            Some("claude"),
            true,
            Some("ses_cleared"),
            vec![],
            Some("/work/c"),
            vec![],
            false,
        );
        cleared_term.program_resume = None;
        assert!(store.observe_terminal(&cleared_term, Some("local"), &catalog, 305));
        assert!(store.get(host, pane_cleared).is_none());

        // Replacing OSC 7577 with a plugin-registered resume preserves SavedSession.
        let pane_plugin = Uuid::new_v4();
        assert!(store.observe_terminal(
            &live_term(
                host,
                epoch,
                pane_plugin,
                Some("codex"),
                true,
                Some("ses_plugin"),
                vec![],
                Some("/work/p"),
                vec![],
                true,
            ),
            Some("local"),
            &catalog,
            306,
        ));
        let mut plugin_override = live_term(
            host,
            epoch,
            pane_plugin,
            Some("codex"),
            true,
            Some("ses_plugin"),
            vec![],
            Some("/work/p"),
            vec![],
            false,
        );
        plugin_override.program_resume = Some(ProgramResumeSummary {
            program: "codex".into(),
            cwd: Some("/work/p".into()),
            reported_unix_secs: 1_700_000_001,
            arg_count: 3,
            osc_7577: false,
            source_plugin_id: Some("corvid.ai-agents".into()),
        });
        assert!(!store.observe_terminal(&plugin_override, Some("local"), &catalog, 307));
        assert!(store.get(host, pane_plugin).is_some());

        // TerminalRemoved keeps persisted records.
        store.observe_terminal_removed(host, pane_restarted);
        assert!(store.get(host, pane_restarted).is_some());
    }

    #[test]
    fn evicts_oldest_saved_session_above_cap() {
        let catalog = ProviderCatalog::default();
        let mut store = SavedSessionStore::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();

        for i in 0..=MAX_SAVED_SESSIONS {
            let pane = Uuid::from_u128(1000 + i as u128);
            store.observe_terminal(
                &live_term(
                    host,
                    epoch,
                    pane,
                    Some("claude"),
                    true,
                    Some(&format!("ses_{i}")),
                    vec![],
                    Some("/work"),
                    vec![],
                    false,
                ),
                Some("local"),
                &catalog,
                i as u64,
            );
        }
        assert_eq!(store.all(None).len(), MAX_SAVED_SESSIONS);
        assert!(store.get(host, Uuid::from_u128(1000)).is_none());
        assert!(
            store
                .get(host, Uuid::from_u128(1000 + MAX_SAVED_SESSIONS as u128))
                .is_some()
        );
    }
}
