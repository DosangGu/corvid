use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::runtime::executor::{self, Task};
use anyhow::{Result, bail, ensure};
use corvid_async::watch;
use corvid_core::agent::{AgentSessionKey, Provider, ProviderId, valid_session_id};
use corvid_core::layout::Layout;
use corvid_core::layout::{CwdObservation, Location};
use corvid_protocol::wire::{HistoricalRun, ProgramResumeInfo, ProgramStatus};
use serde::{Deserialize, Serialize};

use crate::agents::history::{History, RunRecord};
use crate::runtime::platform::{StateDirectory, StateLock};

const STATE: &str = "state.json";
const BACKUP: &str = "state.json.bak";
const QUARANTINE: &str = "state.json.corrupt";
const SCHEMA_VERSION: u32 = 5;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const DEBOUNCE: Duration = Duration::from_secs(1);

#[derive(Serialize)]
struct Save<'a> {
    schema_version: u32,
    #[serde(flatten)]
    stored: &'a Stored,
}

#[derive(Deserialize)]
struct Version {
    schema_version: u32,
}

#[derive(Deserialize)]
struct LegacyLayout {
    layout: Layout,
}

#[derive(Clone, Deserialize, Serialize)]
struct Stored {
    layout: Arc<Layout>,
    history: Arc<History>,
    #[serde(default)]
    resumes: Arc<BTreeMap<Uuid, SavedSession>>,
    #[serde(default, skip_serializing_if = "is_empty_program_resumes")]
    program_resumes: Arc<BTreeMap<Uuid, SavedProgramResume>>,
    #[serde(default, skip_serializing_if = "is_empty_auto_restore_guards")]
    auto_restore_guards: Arc<BTreeMap<Uuid, AutoRestoreGuard>>,
}

fn is_empty_program_resumes(map: &Arc<BTreeMap<Uuid, SavedProgramResume>>) -> bool {
    map.is_empty()
}

fn is_empty_auto_restore_guards(map: &Arc<BTreeMap<Uuid, AutoRestoreGuard>>) -> bool {
    map.is_empty()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct AutoRestoreGuard {
    pub(crate) last_attempt_unix_secs: u64,
    pub(crate) consecutive_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct SavedProgramResume {
    pub(crate) argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) cwd_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owner_uid: Option<u32>,
    pub(crate) reported_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_id: Option<ProviderId>,
}

impl SavedProgramResume {
    pub(crate) fn matches_current_user(&self) -> bool {
        #[cfg(unix)]
        {
            self.owner_uid
                .is_none_or(|uid| uid == nix::unistd::geteuid().as_raw())
        }
        #[cfg(not(unix))]
        {
            let _ = self.owner_uid;
            true
        }
    }

    pub(crate) fn summary(&self) -> ProgramResumeInfo {
        let raw_prog = self.argv.first().map(String::as_str).unwrap_or("");
        let base = raw_prog
            .rsplit(['/', '\\'])
            .next()
            .filter(|part| !part.is_empty())
            .unwrap_or(raw_prog);
        let program = sanitize_bounded_display(base, 128);
        let program = if program.is_empty() {
            "program".to_owned()
        } else {
            program
        };
        let cwd = self
            .cwd
            .as_deref()
            .map(|path| sanitize_bounded_display(path, 1024))
            .filter(|path| !path.is_empty());
        ProgramResumeInfo {
            program,
            cwd,
            reported_unix_secs: self.reported_unix_secs,
            provider_id: self.provider_id.as_ref().map(|id| id.as_str().to_owned()),
            arg_count: u32::try_from(self.argv.len()).unwrap_or(u32::MAX),
            osc_7577: true,
        }
    }
}

fn sanitize_bounded_display(value: &str, max_bytes: usize) -> String {
    let cleaned = corvid_core::layout::clean_title(value);
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct SavedSession {
    pub(crate) key: AgentSessionKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) cwd: Option<CwdObservation>,
    pub(crate) verified: bool,
}

impl SavedSession {
    pub(crate) fn resolved_provider_id(&self) -> ProviderId {
        self.provider_id
            .clone()
            .unwrap_or_else(|| ProviderId::from_provider(self.key.provider))
    }

    pub(crate) fn summary(
        &self,
        providers: &crate::agents::provider_registry::ProviderRegistry,
    ) -> Option<ProgramResumeInfo> {
        if !self.verified || !self.key.has_valid_id() {
            return None;
        }
        let provider_id = self.resolved_provider_id();
        if !providers.supports_resume(&provider_id) {
            return None;
        }
        let program = providers
            .launch_program(&provider_id)
            .unwrap_or(provider_id.as_str());
        let program = sanitize_bounded_display(program, 128);
        if program.is_empty() {
            return None;
        }
        let cwd = self
            .cwd
            .as_ref()
            .and_then(|cwd| crate::runtime::platform::decode_os_string(&cwd.path))
            .and_then(|os| os.into_string().ok())
            .map(|path| sanitize_bounded_display(&path, 1024))
            .filter(|path| !path.is_empty());
        Some(ProgramResumeInfo {
            program,
            cwd,
            reported_unix_secs: self
                .cwd
                .as_ref()
                .map_or(0, |cwd| cwd.observed_unix_ms / 1000),
            provider_id: Some(provider_id.as_str().to_owned()),
            arg_count: 0,
            osc_7577: false,
        })
    }
}

impl Stored {
    fn from_layout(layout: Layout) -> Self {
        Self {
            layout: Arc::new(layout),
            history: Arc::new(History::default()),
            resumes: Arc::default(),
            program_resumes: Arc::default(),
            auto_restore_guards: Arc::default(),
        }
    }

    fn same_revision(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.layout, &other.layout)
            && Arc::ptr_eq(&self.history, &other.history)
            && Arc::ptr_eq(&self.resumes, &other.resumes)
            && Arc::ptr_eq(&self.program_resumes, &other.program_resumes)
            && Arc::ptr_eq(&self.auto_restore_guards, &other.auto_restore_guards)
    }
}

struct Saved {
    stored: Stored,
    succeeded: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Recovery {
    Normal,
    Backup,
    Fresh,
}

#[derive(Clone, Copy)]
pub(crate) enum SaveState {
    Saved,
    Pending,
    Failed,
}

#[derive(Clone)]
pub(crate) struct MetadataView {
    updates: watch::Receiver<Stored>,
    display: watch::Receiver<DisplayLayout>,
    saved: watch::Receiver<Saved>,
    history: watch::Receiver<Arc<Vec<HistoricalRun>>>,
    pub(crate) recovery: Recovery,
}

impl MetadataView {
    pub(crate) fn history(&self) -> Arc<Vec<HistoricalRun>> {
        Arc::clone(&self.history.borrow())
    }

    pub(crate) fn display_layout(&self) -> Arc<Layout> {
        Arc::clone(&self.display.borrow().layout)
    }

    pub(crate) fn save_state(&self) -> SaveState {
        let current = self.updates.borrow();
        let saved = self.saved.borrow();
        if !current.same_revision(&saved.stored) {
            SaveState::Pending
        } else if saved.succeeded {
            SaveState::Saved
        } else {
            SaveState::Failed
        }
    }

    pub(crate) async fn wait_saved(&mut self) -> bool {
        loop {
            match self.save_state() {
                SaveState::Saved => return true,
                SaveState::Failed => return false,
                SaveState::Pending => {}
            }
            if self.saved.changed().await.is_err() {
                return false;
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct DisplayLayout {
    pub(crate) layout: Arc<Layout>,
    pub(crate) titles: Arc<HashMap<Uuid, String>>,
    pub(crate) program_statuses: Arc<HashMap<Uuid, ProgramStatus>>,
    pub(crate) program_resumes: Arc<HashMap<Uuid, ProgramResumeInfo>>,
    pub(crate) reported_directories: Arc<HashMap<Uuid, corvid_protocol::wire::ReportedDirectory>>,
    pub(crate) execution_contexts: Arc<HashMap<Uuid, corvid_protocol::wire::ExecutionContext>>,
    pub(crate) user_vars: Arc<HashMap<Uuid, Vec<corvid_protocol::wire::UserVar>>>,
    pub(crate) pending_input_panes: Arc<BTreeSet<Uuid>>,
}

#[derive(Clone)]
pub(crate) struct MetadataUpdates(
    watch::Sender<Stored>,
    watch::Sender<DisplayLayout>,
    watch::Sender<Arc<Vec<HistoricalRun>>>,
    async_channel::Sender<()>,
);

impl MetadataUpdates {
    pub(crate) fn saved_session(&self, pane: Uuid) -> Option<SavedSession> {
        self.0.borrow().resumes.get(&pane).cloned()
    }

    pub(crate) fn saved_program_resume(&self, pane: Uuid) -> Option<SavedProgramResume> {
        self.0.borrow().program_resumes.get(&pane).cloned()
    }

    pub(crate) fn auto_restore_guard(&self, pane: Uuid) -> Option<AutoRestoreGuard> {
        self.0.borrow().auto_restore_guards.get(&pane).cloned()
    }

    pub(crate) fn record_auto_restore_attempts(&self, attempts: &[(Uuid, AutoRestoreGuard)]) {
        if attempts.is_empty() {
            return;
        }
        self.0.send_modify(|stored| {
            let guards = Arc::make_mut(&mut stored.auto_restore_guards);
            for (pane, guard) in attempts {
                guards.insert(*pane, guard.clone());
            }
        });
        let _ = self.3.try_send(());
    }

    pub(crate) fn clear_auto_restore_guard(&self, pane: Uuid) {
        self.0.send_if_modified(|stored| {
            if !stored.auto_restore_guards.contains_key(&pane) {
                return false;
            }
            Arc::make_mut(&mut stored.auto_restore_guards).remove(&pane);
            true
        });
    }

    pub(crate) fn observe_program_resume(
        &self,
        location: Location,
        resume: Option<SavedProgramResume>,
    ) -> bool {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            if !stored.layout.contains(location) {
                return false;
            }
            let previous = stored.program_resumes.get(&location.pane);
            match resume {
                Some(next) => {
                    if previous == Some(&next) {
                        return false;
                    }
                    Arc::make_mut(&mut stored.program_resumes).insert(location.pane, next);
                    if stored.auto_restore_guards.contains_key(&location.pane) {
                        Arc::make_mut(&mut stored.auto_restore_guards).remove(&location.pane);
                    }
                    changed = true;
                    true
                }
                None => {
                    if previous.is_none() {
                        return false;
                    }
                    Arc::make_mut(&mut stored.program_resumes).remove(&location.pane);
                    if stored.auto_restore_guards.contains_key(&location.pane) {
                        Arc::make_mut(&mut stored.auto_restore_guards).remove(&location.pane);
                    }
                    changed = true;
                    true
                }
            }
        });
        changed
    }

    pub(crate) fn clear_program_resume(&self, pane: Uuid) -> bool {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            if !stored.program_resumes.contains_key(&pane) {
                return false;
            }
            Arc::make_mut(&mut stored.program_resumes).remove(&pane);
            changed = true;
            true
        });
        changed
    }

    /// Clears both OSC 7577 `program_resumes` and template `SavedSession` for `pane`
    /// when an authenticated `OSC 7577` `clear=1` indicates an intentional exit.
    pub(crate) fn clear_pane_resume_records(&self, pane: Uuid) -> bool {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            let had_7577 = stored.program_resumes.contains_key(&pane);
            let had_session = stored.resumes.contains_key(&pane);
            if !had_7577 && !had_session {
                return false;
            }
            if had_7577 {
                Arc::make_mut(&mut stored.program_resumes).remove(&pane);
            }
            if had_session {
                Arc::make_mut(&mut stored.resumes).remove(&pane);
            }
            if stored.auto_restore_guards.contains_key(&pane) {
                Arc::make_mut(&mut stored.auto_restore_guards).remove(&pane);
            }
            changed = true;
            true
        });
        changed
    }

    pub(crate) fn pane_resume_summaries(
        &self,
        providers: &crate::agents::provider_registry::ProviderRegistry,
    ) -> HashMap<Uuid, ProgramResumeInfo> {
        let stored = self.0.borrow();
        let mut summaries = HashMap::new();
        for (&pane, session) in stored.resumes.iter() {
            if let Some(info) = session.summary(providers) {
                summaries.insert(pane, info);
            }
        }
        for (&pane, resume) in stored.program_resumes.iter() {
            if resume.matches_current_user() && !resume.argv.is_empty() {
                summaries.insert(pane, resume.summary());
            }
        }
        summaries
    }

    #[cfg(test)]
    pub(crate) fn observe_session(&self, location: Location, key: Option<AgentSessionKey>) {
        let mapped = key.map(|key| {
            let provider_id = ProviderId::from_provider(key.provider);
            (provider_id, key.provider_session_id)
        });
        self.observe_provider_session(location, mapped);
    }

    pub(crate) fn observe_provider_session(
        &self,
        location: Location,
        session: Option<(ProviderId, String)>,
    ) {
        self.0.send_if_modified(|stored| {
            if !stored.layout.contains(location) {
                return false;
            }
            let previous = stored.resumes.get(&location.pane);
            let next = match session.filter(|(_, id)| valid_session_id(id)) {
                Some((provider_id, provider_session_id)) => {
                    let key = AgentSessionKey {
                        provider: provider_id
                            .into_known_provider()
                            .unwrap_or(Provider::Terminal),
                        provider_session_id,
                    };
                    SavedSession {
                        key,
                        provider_id: Some(provider_id),
                        cwd: stored.layout.last_cwd(location).cloned(),
                        verified: true,
                    }
                }
                None => match previous {
                    Some(saved) if saved.verified => SavedSession {
                        verified: false,
                        ..saved.clone()
                    },
                    _ => return false,
                },
            };
            if previous == Some(&next) {
                return false;
            }
            let is_verified = next.verified;
            Arc::make_mut(&mut stored.resumes).insert(location.pane, next);
            if is_verified && stored.auto_restore_guards.contains_key(&location.pane) {
                Arc::make_mut(&mut stored.auto_restore_guards).remove(&location.pane);
            }
            true
        });
    }

    pub(crate) fn refresh_saved_session_cwd(&self, location: Location, cwd: CwdObservation) {
        self.0.send_if_modified(|stored| {
            let Some(previous) = stored.resumes.get(&location.pane) else {
                return false;
            };
            if !previous.verified || previous.cwd.as_ref() == Some(&cwd) {
                return false;
            }
            let mut updated = previous.clone();
            updated.cwd = Some(cwd);
            Arc::make_mut(&mut stored.resumes).insert(location.pane, updated);
            true
        });
    }

    fn new(updates: watch::Sender<Stored>, flush: async_channel::Sender<()>) -> Self {
        let titles = Arc::new(HashMap::new());
        let (layout, history) = {
            let stored = updates.borrow();
            (
                Arc::new(stored.layout.display(&titles)),
                Arc::new(stored.history.wire()),
            )
        };
        let display = DisplayLayout {
            layout,
            titles,
            program_statuses: Arc::default(),
            program_resumes: Arc::default(),
            reported_directories: Arc::default(),
            execution_contexts: Arc::default(),
            user_vars: Arc::default(),
            pending_input_panes: Arc::default(),
        };
        Self(
            updates,
            watch::channel(display).0,
            watch::channel(history).0,
            flush,
        )
    }

    pub(crate) fn publish_display(&self, titles: &Arc<HashMap<Uuid, String>>) {
        let layout = Arc::new(self.layout().display(titles));
        self.1.send_modify(|display| {
            display.layout = layout;
            display.titles = Arc::clone(titles);
        });
    }

    pub(crate) fn publish_program_status(&self, pane: Uuid, status: Option<ProgramStatus>) {
        self.1.send_modify(|display| {
            let statuses = Arc::make_mut(&mut display.program_statuses);
            if let Some(status) = status {
                statuses.insert(pane, status);
            } else {
                statuses.remove(&pane);
            }
        });
    }

    pub(crate) fn publish_program_resume(&self, pane: Uuid, resume: Option<ProgramResumeInfo>) {
        self.1.send_modify(|display| {
            let resumes = Arc::make_mut(&mut display.program_resumes);
            if let Some(resume) = resume {
                resumes.insert(pane, resume);
            } else {
                resumes.remove(&pane);
            }
        });
    }

    pub(crate) fn publish_reported_directory(
        &self,
        pane: Uuid,
        directory: Option<corvid_protocol::wire::ReportedDirectory>,
    ) {
        self.1.send_modify(|display| {
            let directories = Arc::make_mut(&mut display.reported_directories);
            if let Some(directory) = directory {
                directories.insert(pane, directory);
            } else {
                directories.remove(&pane);
            }
        });
    }

    pub(crate) fn publish_execution_context(
        &self,
        pane: Uuid,
        context: Option<corvid_protocol::wire::ExecutionContext>,
    ) {
        self.1.send_modify(|display| {
            let contexts = Arc::make_mut(&mut display.execution_contexts);
            if let Some(context) = context {
                contexts.insert(pane, context);
            } else {
                contexts.remove(&pane);
            }
        });
    }

    pub(crate) fn publish_user_vars(&self, pane: Uuid, vars: Vec<corvid_protocol::wire::UserVar>) {
        self.1.send_modify(|display| {
            let all_vars = Arc::make_mut(&mut display.user_vars);
            if vars.is_empty() {
                all_vars.remove(&pane);
            } else {
                all_vars.insert(pane, vars);
            }
        });
    }

    pub(crate) fn publish_pending_input_panes(&self, panes: BTreeSet<Uuid>) {
        self.1.send_if_modified(|display| {
            if *display.pending_input_panes == panes {
                return false;
            }
            display.pending_input_panes = Arc::new(panes);
            true
        });
    }

    pub(crate) fn display(&self) -> DisplayLayout {
        self.1.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn in_memory(layout: Layout) -> Self {
        let (updates, _) = watch::channel(Stored::from_layout(layout));
        let (flush, _) = async_channel::bounded(1);
        Self::new(updates, flush)
    }

    pub(crate) fn layout(&self) -> Arc<Layout> {
        Arc::clone(&self.0.borrow().layout)
    }

    pub(crate) fn update(
        &self,
        layout: Option<Arc<Layout>>,
        history: impl Iterator<Item = RunRecord>,
    ) {
        let mut history = history.peekable();
        if layout.is_none() && history.peek().is_none() {
            return;
        }
        let mut history_updated = false;
        self.0.send_if_modified(|stored| {
            let mut changed = false;
            if let Some(layout) = layout {
                changed = true;
                let panes: std::collections::HashSet<_> =
                    layout.locations().map(|location| location.pane).collect();
                if stored.resumes.keys().any(|pane| !panes.contains(pane)) {
                    Arc::make_mut(&mut stored.resumes).retain(|pane, _| panes.contains(pane));
                }
                if stored
                    .program_resumes
                    .keys()
                    .any(|pane| !panes.contains(pane))
                {
                    Arc::make_mut(&mut stored.program_resumes)
                        .retain(|pane, _| panes.contains(pane));
                }
                if stored
                    .auto_restore_guards
                    .keys()
                    .any(|pane| !panes.contains(pane))
                {
                    Arc::make_mut(&mut stored.auto_restore_guards)
                        .retain(|pane, _| panes.contains(pane));
                }
                stored.layout = layout;
            }
            if history.peek().is_some() {
                // Retain the published revision when an observation only changes transient state.
                let mut next = Arc::clone(&stored.history);
                let records = Arc::make_mut(&mut next);
                let mut updated = false;
                for record in history {
                    updated |= records.record(record);
                }
                if updated {
                    stored.history = next;
                    changed = true;
                    history_updated = true;
                }
            }
            changed
        });
        if history_updated {
            let wire = Arc::new(self.0.borrow().history.wire());
            self.2.send_if_modified(|current| {
                if *current == wire {
                    return false;
                }
                *current = wire;
                true
            });
        }
    }
}

pub(crate) fn start(
    directory: StateDirectory,
    lock: StateLock,
) -> Result<(MetadataView, MetadataUpdates, Task)> {
    let (stored, bytes, recovery) = load(&directory)?;
    let mut store = Store {
        directory,
        _lock: lock,
        last_good: bytes,
    };
    // Convert validated legacy files through the normal backup and replace path.
    if serde_json::from_slice::<Version>(&store.last_good)?.schema_version != SCHEMA_VERSION {
        store.save(&stored)?;
    }
    let (updates, snapshots) = watch::channel(stored.clone());
    let (flush_tx, flush_rx) = async_channel::bounded(1);
    let updates = MetadataUpdates::new(updates, flush_tx);
    let history = updates.2.subscribe();
    let (results, saved) = watch::channel(Saved {
        stored,
        succeeded: true,
    });
    let task = executor::spawn(write_loop(store, snapshots.clone(), results, flush_rx));
    Ok((
        MetadataView {
            updates: snapshots,
            display: updates.1.subscribe(),
            saved,
            history,
            recovery,
        },
        updates,
        task,
    ))
}

async fn write_loop(
    mut store: Store,
    mut updates: watch::Receiver<Stored>,
    saved: watch::Sender<Saved>,
    flush_rx: async_channel::Receiver<()>,
) {
    const RETRY_BACKOFFS: [Duration; 3] = [
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_millis(1000),
    ];
    const FAILED_RETRY_INTERVAL: Duration = Duration::from_secs(2);

    let mut last_failed = false;
    loop {
        if last_failed {
            corvid_async::select! {
                changed = updates.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = crate::runtime::executor::time::sleep(FAILED_RETRY_INTERVAL) => {}
            }
        } else if updates.changed().await.is_err() {
            return;
        }
        corvid_async::select! {
            _ = crate::runtime::executor::time::sleep(DEBOUNCE) => {}
            _ = flush_rx.recv() => {}
        }
        while flush_rx.try_recv().is_ok() {}
        let stored = updates.borrow_and_update().clone();

        let mut retry_idx = 0usize;
        let succeeded = loop {
            let snapshot = stored.clone();
            let result = executor::blocking(move || {
                let result = store.save(&snapshot);
                (store, result)
            })
            .await;
            match result {
                Ok((next_store, Ok(()))) => {
                    store = next_store;
                    break true;
                }
                Ok((next_store, Err(error))) => {
                    store = next_store;
                    eprintln!("corvid daemon: metadata save failed: {error:#}");
                    if let Some(delay) = RETRY_BACKOFFS.get(retry_idx).copied() {
                        retry_idx += 1;
                        let mut preempted = false;
                        corvid_async::select! {
                            changed = updates.changed() => {
                                if changed.is_err() {
                                    saved.send_replace(Saved { stored, succeeded: false });
                                    return;
                                }
                                preempted = true;
                            }
                            _ = crate::runtime::executor::time::sleep(delay) => {}
                        }
                        if preempted {
                            break false;
                        }
                    } else {
                        break false;
                    }
                }
                Err(_) => {
                    saved.send_replace(Saved {
                        stored,
                        succeeded: false,
                    });
                    return;
                }
            }
        };
        last_failed = !succeeded;
        saved.send_replace(Saved { stored, succeeded });
    }
}

struct Store {
    directory: StateDirectory,
    _lock: StateLock,
    last_good: Vec<u8>,
}

impl Store {
    fn save(&mut self, stored: &Stored) -> Result<()> {
        let bytes = encode(stored)?;
        if bytes != self.last_good {
            match read(&self.directory, STATE)? {
                Candidate::Valid(_, current) if current == self.last_good => {}
                _ => bail!("layout file changed outside the daemon; restart to reload it"),
            }
            self.directory
                .replace_private_file(BACKUP, &self.last_good)?;
            self.directory.replace_private_file(STATE, &bytes)?;
            self.last_good = bytes;
        }
        Ok(())
    }
}

enum Candidate {
    Missing,
    Valid(Stored, Vec<u8>),
    Damaged(Vec<u8>),
}

fn load(directory: &StateDirectory) -> Result<(Stored, Vec<u8>, Recovery)> {
    let damaged = match read(directory, STATE)? {
        Candidate::Valid(layout, bytes) => return Ok((layout, bytes, Recovery::Normal)),
        Candidate::Damaged(bytes) => Some(bytes),
        Candidate::Missing => None,
    };

    let backup = read(directory, BACKUP)?;
    if let Some(bytes) = &damaged {
        directory.replace_private_file(QUARANTINE, bytes)?;
        eprintln!("corvid daemon: damaged layout retained in {QUARANTINE}");
    }
    if let Candidate::Valid(layout, bytes) = backup {
        directory.replace_private_file(STATE, &bytes)?;
        eprintln!("corvid daemon: restored layout from {BACKUP}");
        return Ok((layout, bytes, Recovery::Backup));
    }

    let stored = Stored::from_layout(Layout::empty_terminal());
    let bytes = encode(&stored)?;
    directory.replace_private_file(STATE, &bytes)?;
    let recovery = if damaged.is_some() || matches!(backup, Candidate::Damaged(_)) {
        eprintln!("corvid daemon: using a fresh empty layout");
        Recovery::Fresh
    } else {
        Recovery::Normal
    };
    Ok((stored, bytes, recovery))
}

fn read(directory: &StateDirectory, name: &str) -> Result<Candidate> {
    let Some(bytes) = directory.read_private_file(name, MAX_BYTES)? else {
        return Ok(Candidate::Missing);
    };
    let Ok(version) = serde_json::from_slice::<Version>(&bytes) else {
        return Ok(Candidate::Damaged(bytes));
    };
    let stored = match version.schema_version {
        1 => serde_json::from_slice::<LegacyLayout>(&bytes)
            .map(|old| Stored::from_layout(old.layout)),
        2 | 3 | 4 | SCHEMA_VERSION => serde_json::from_slice::<Stored>(&bytes),
        version => bail!(
            "{name} uses unsupported layout schema {}; use a compatible Corvid version",
            version
        ),
    };
    let stored = stored.map(|mut stored| {
        if version.schema_version < 5 {
            stored.resumes = Arc::default();
        }
        if version.schema_version < 4 {
            for workspace in &mut Arc::make_mut(&mut stored.layout).workspaces {
                for tab in &mut workspace.tabs {
                    let generated = tab.label == "Shell"
                        || tab
                            .label
                            .strip_prefix("Shell ")
                            .is_some_and(|suffix| suffix.parse::<usize>().is_ok());
                    tab.manual_name = (!generated).then(|| tab.label.clone());
                }
            }
        }
        stored
    });
    match stored {
        Ok(stored)
            if stored.layout.validate().is_ok()
                && stored.history.validate()
                && valid_resumes(&stored) =>
        {
            Ok(Candidate::Valid(stored, bytes))
        }
        _ => Ok(Candidate::Damaged(bytes)),
    }
}

fn encode(stored: &Stored) -> Result<Vec<u8>> {
    stored.layout.validate()?;
    ensure!(valid_resumes(stored), "invalid saved agent sessions");
    let mut bytes = serde_json::to_vec(&Save {
        schema_version: SCHEMA_VERSION,
        stored,
    })?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "metadata exceeds the size limit"
    );
    Ok(bytes)
}

fn valid_resumes(stored: &Stored) -> bool {
    let panes: std::collections::HashSet<_> = stored
        .layout
        .locations()
        .map(|location| location.pane)
        .collect();
    stored.resumes.iter().all(|(pane, saved)| {
        panes.contains(pane)
            && saved.key.has_valid_id()
            && saved.cwd.as_ref().is_none_or(|cwd| {
                !cwd.path.is_empty() && cwd.path.len() <= 4096 && !cwd.path.contains(&0)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_core::agent::Provider;
    use corvid_core::layout::CloseTarget;

    fn key(id: &str) -> AgentSessionKey {
        AgentSessionKey {
            provider: Provider::Claude,
            provider_session_id: id.into(),
        }
    }

    #[test]
    fn saved_sessions_follow_pane_identity_and_are_removed_with_the_pane() {
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let second = layout.add_tab(first.workspace, "Second".into()).unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        metadata.observe_session(first, Some(key("first")));
        metadata.observe_session(second, Some(key("second")));
        metadata.observe_session(first, Some(key("switched")));
        assert_eq!(
            metadata.saved_session(first.pane).unwrap().key,
            key("switched")
        );
        assert_eq!(
            metadata.saved_session(second.pane).unwrap().key,
            key("second")
        );
        metadata.observe_session(first, None);
        assert!(!metadata.saved_session(first.pane).unwrap().verified);
        let mut layout = metadata.layout();
        Arc::make_mut(&mut layout)
            .close(CloseTarget::Pane(first))
            .unwrap();
        metadata.update(Some(layout), std::iter::empty());
        assert!(metadata.saved_session(first.pane).is_none());
        assert!(metadata.saved_session(second.pane).is_some());
        // A late event from a deleted pane cannot recreate its resume entry.
        metadata.observe_session(first, Some(key("late")));
        assert!(metadata.saved_session(first.pane).is_none());
    }

    #[test]
    fn custom_provider_session_roundtrips_and_refreshes_cwd() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let mut layout = Layout::empty_terminal();
        let pane = layout.primary().unwrap();
        let initial_cwd = CwdObservation {
            path: root.path().as_os_str().as_encoded_bytes().to_vec(),
            source: corvid_core::layout::CwdSource::LaunchDirectory,
            observed_unix_ms: 1,
        };
        layout.record_cwd(pane, initial_cwd.clone()).unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        let aider = ProviderId::parse("aider").unwrap();
        metadata.observe_provider_session(pane, Some((aider.clone(), "ses_custom_1".into())));

        let updated_dir = root.path().join("sub");
        std::fs::create_dir_all(&updated_dir).unwrap();
        let updated_cwd = CwdObservation {
            path: updated_dir.as_os_str().as_encoded_bytes().to_vec(),
            source: corvid_core::layout::CwdSource::ProcessDirectory,
            observed_unix_ms: 2,
        };
        metadata.refresh_saved_session_cwd(pane, updated_cwd.clone());

        let saved = metadata.saved_session(pane.pane).unwrap();
        assert_eq!(saved.resolved_provider_id(), aider);
        assert_eq!(saved.key.provider_session_id, "ses_custom_1");
        assert_eq!(saved.cwd, Some(updated_cwd.clone()));
        assert!(saved.verified);

        let bytes = serde_json::to_vec(&Save {
            schema_version: SCHEMA_VERSION,
            stored: &metadata.0.borrow(),
        })
        .unwrap();
        directory.replace_private_file(STATE, &bytes).unwrap();
        let Candidate::Valid(reloaded, _) = read(&directory, STATE).unwrap() else {
            panic!("reloaded state rejected")
        };
        let reloaded_saved = reloaded.resumes.get(&pane.pane).unwrap();
        assert_eq!(reloaded_saved.resolved_provider_id(), aider);
        assert_eq!(reloaded_saved.key.provider_session_id, "ses_custom_1");
        assert_eq!(reloaded_saved.cwd, Some(updated_cwd));
    }

    #[test]
    fn older_schemas_load_without_inventing_pane_sessions_and_newer_state_is_untouched() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        for schema in 1..=4 {
            let mut value =
                serde_json::to_value(Stored::from_layout(Layout::empty_terminal())).unwrap();
            value["schema_version"] = schema.into();
            let bytes = serde_json::to_vec(&value).unwrap();
            directory.replace_private_file(STATE, &bytes).unwrap();
            let Candidate::Valid(stored, _) = read(&directory, STATE).unwrap() else {
                panic!("legacy state rejected")
            };
            assert!(stored.resumes.is_empty());
            assert!(stored.layout.primary().is_some());
        }
        let bytes = br#"{"schema_version":99,"future":true}"#;
        directory.replace_private_file(STATE, bytes).unwrap();
        assert!(load(&directory).is_err());
        assert_eq!(
            directory
                .read_private_file(STATE, MAX_BYTES)
                .unwrap()
                .unwrap(),
            bytes
        );
    }

    #[compio::test]
    async fn metadata_view_history_updates_live_when_run_record_is_captured() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let lock = directory.lock_storage().unwrap();
        let (view, updates, saver) = start(directory, lock).unwrap();
        assert!(view.history().is_empty());

        let layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let mut osc = crate::agents::osc::OscAgents::default();
        let term = Uuid::new_v4();
        osc.record_program_status(
            term,
            location,
            Some(&corvid_protocol::wire::ProgramStatus {
                phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                app: "claude".into(),
                osc_7501: true,
                ..Default::default()
            }),
        );
        let record = osc.retire_terminal(term, Uuid::new_v4()).unwrap();
        updates.update(None, std::iter::once(record));
        assert_eq!(view.history().len(), 1);
        drop(updates);
        drop(view);
        let _ = saver.finish().await;
    }
}
