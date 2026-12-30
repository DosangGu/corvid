use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::runtime::executor::{self, Task};
use anyhow::{Result, bail, ensure};
use corvid_async::watch;
use corvid_core::layout::Layout;
use corvid_core::layout::Location;
use corvid_protocol::wire::{
    ProgramResumeInfo, ProgramStatus, TerminalExitStatus, TerminalProcessInfo,
};
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Deserialize, Serialize)]
struct Stored {
    layout: Arc<Layout>,
    #[serde(default, skip_serializing_if = "is_empty_program_resumes")]
    program_resumes: Arc<BTreeMap<Uuid, SavedProgramResume>>,
    #[serde(default, skip_serializing_if = "is_empty_plugin_resumes")]
    plugin_resumes: Arc<BTreeMap<Uuid, SavedPluginResume>>,
    #[serde(default, skip_serializing_if = "is_empty_auto_restore_guards")]
    auto_restore_guards: Arc<BTreeMap<Uuid, AutoRestoreGuard>>,
    #[serde(default, skip_serializing_if = "is_empty_recent_commands")]
    recent_commands: Arc<Vec<String>>,
}

fn is_empty_program_resumes(map: &Arc<BTreeMap<Uuid, SavedProgramResume>>) -> bool {
    map.is_empty()
}

fn is_empty_plugin_resumes(map: &Arc<BTreeMap<Uuid, SavedPluginResume>>) -> bool {
    map.is_empty()
}

fn is_empty_auto_restore_guards(map: &Arc<BTreeMap<Uuid, AutoRestoreGuard>>) -> bool {
    map.is_empty()
}

fn is_empty_recent_commands(list: &Arc<Vec<String>>) -> bool {
    list.is_empty()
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
            arg_count: u32::try_from(self.argv.len()).unwrap_or(u32::MAX),
            osc_7577: true,
            source_plugin_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct SavedPluginResume {
    pub(crate) plugin_id: String,
    pub(crate) argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) cwd_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owner_uid: Option<u32>,
    pub(crate) reported_unix_secs: u64,
}

impl SavedPluginResume {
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

    pub(crate) fn to_saved_program_resume(&self) -> SavedProgramResume {
        SavedProgramResume {
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            cwd_required: self.cwd_required,
            owner_uid: self.owner_uid,
            reported_unix_secs: self.reported_unix_secs,
        }
    }

    pub(crate) fn summary(&self) -> ProgramResumeInfo {
        let mut summary = self.to_saved_program_resume().summary();
        summary.osc_7577 = false;
        let plugin_id = sanitize_bounded_display(&self.plugin_id, 128);
        summary.source_plugin_id = (!plugin_id.is_empty()).then_some(plugin_id);
        summary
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

impl Stored {
    fn from_layout(layout: Layout) -> Self {
        Self {
            layout: Arc::new(layout),
            program_resumes: Arc::default(),
            plugin_resumes: Arc::default(),
            auto_restore_guards: Arc::default(),
            recent_commands: Arc::default(),
        }
    }

    fn same_revision(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.layout, &other.layout)
            && Arc::ptr_eq(&self.program_resumes, &other.program_resumes)
            && Arc::ptr_eq(&self.plugin_resumes, &other.plugin_resumes)
            && Arc::ptr_eq(&self.auto_restore_guards, &other.auto_restore_guards)
            && Arc::ptr_eq(&self.recent_commands, &other.recent_commands)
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
    flush: async_channel::Sender<()>,
    pub(crate) recovery: Recovery,
}

impl MetadataView {
    pub(crate) fn display_layout(&self) -> Arc<Layout> {
        Arc::clone(&self.display.borrow().layout)
    }

    pub(crate) fn display(&self) -> DisplayLayout {
        self.display.borrow().clone()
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
                SaveState::Pending => {
                    let _ = self.flush.try_send(());
                }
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
    pub(crate) exit_statuses: Arc<HashMap<Uuid, TerminalExitStatus>>,
    pub(crate) program_resumes: Arc<HashMap<Uuid, ProgramResumeInfo>>,
    pub(crate) reported_directories: Arc<HashMap<Uuid, corvid_protocol::wire::ReportedDirectory>>,
    pub(crate) execution_contexts: Arc<HashMap<Uuid, corvid_protocol::wire::ExecutionContext>>,
    pub(crate) user_vars: Arc<HashMap<Uuid, Vec<corvid_protocol::wire::UserVar>>>,
    pub(crate) processes: Arc<HashMap<Uuid, TerminalProcessInfo>>,
}

#[derive(Clone)]
pub(crate) struct MetadataUpdates(
    watch::Sender<Stored>,
    watch::Sender<DisplayLayout>,
    async_channel::Sender<()>,
);

impl MetadataUpdates {
    pub(crate) fn subscribe_display(&self) -> watch::Receiver<DisplayLayout> {
        self.1.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn saved_program_resume(&self, pane: Uuid) -> Option<SavedProgramResume> {
        self.0.borrow().program_resumes.get(&pane).cloned()
    }

    pub(crate) fn effective_resume(&self, pane: Uuid) -> Option<SavedProgramResume> {
        let stored = self.0.borrow();
        if let Some(plugin) = stored
            .plugin_resumes
            .get(&pane)
            .filter(|resume| resume.matches_current_user() && !resume.argv.is_empty())
        {
            return Some(plugin.to_saved_program_resume());
        }
        stored
            .program_resumes
            .get(&pane)
            .filter(|resume| resume.matches_current_user() && !resume.argv.is_empty())
            .cloned()
    }

    pub(crate) fn effective_resume_summary(&self, pane: Uuid) -> Option<ProgramResumeInfo> {
        let stored = self.0.borrow();
        if let Some(plugin) = stored
            .plugin_resumes
            .get(&pane)
            .filter(|resume| resume.matches_current_user() && !resume.argv.is_empty())
        {
            return Some(plugin.summary());
        }
        stored
            .program_resumes
            .get(&pane)
            .filter(|resume| resume.matches_current_user() && !resume.argv.is_empty())
            .map(SavedProgramResume::summary)
    }

    pub(crate) fn observe_plugin_resume(
        &self,
        location: Location,
        resume: SavedPluginResume,
    ) -> bool {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            if !stored.layout.contains(location) {
                return false;
            }
            if stored.plugin_resumes.get(&location.pane) == Some(&resume) {
                return false;
            }
            Arc::make_mut(&mut stored.plugin_resumes).insert(location.pane, resume);
            if stored.auto_restore_guards.contains_key(&location.pane) {
                Arc::make_mut(&mut stored.auto_restore_guards).remove(&location.pane);
            }
            changed = true;
            true
        });
        changed
    }

    pub(crate) fn clear_plugin_resume(&self, pane: Uuid, expected_plugin_id: Option<&str>) -> bool {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            let Some(existing) = stored.plugin_resumes.get(&pane) else {
                return false;
            };
            if expected_plugin_id.is_some_and(|expected| existing.plugin_id != expected) {
                return false;
            }
            Arc::make_mut(&mut stored.plugin_resumes).remove(&pane);
            if stored.auto_restore_guards.contains_key(&pane) {
                Arc::make_mut(&mut stored.auto_restore_guards).remove(&pane);
            }
            changed = true;
            true
        });
        changed
    }

    pub(crate) fn auto_restore_guard(&self, pane: Uuid) -> Option<AutoRestoreGuard> {
        self.0.borrow().auto_restore_guards.get(&pane).cloned()
    }

    pub(crate) fn recent_commands(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.0.borrow().recent_commands)
    }

    pub(crate) fn record_recent_command(&self, id: &str) {
        let mut changed = false;
        self.0.send_if_modified(|stored| {
            let mut next = (*stored.recent_commands).clone();
            if !corvid_core::navigation::record_recent_command(&mut next, id) {
                return false;
            }
            stored.recent_commands = Arc::new(next);
            changed = true;
            true
        });
        if changed {
            let _ = self.2.try_send(());
        }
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
        let _ = self.2.try_send(());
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
            let had_7577 = stored.program_resumes.contains_key(&pane);
            let had_plugin = stored.plugin_resumes.contains_key(&pane);
            let had_guard = stored.auto_restore_guards.contains_key(&pane);
            if !had_7577 && !had_plugin && !had_guard {
                return false;
            }
            if had_7577 {
                Arc::make_mut(&mut stored.program_resumes).remove(&pane);
            }
            if had_plugin {
                Arc::make_mut(&mut stored.plugin_resumes).remove(&pane);
            }
            if had_guard {
                Arc::make_mut(&mut stored.auto_restore_guards).remove(&pane);
            }
            changed = true;
            true
        });
        changed
    }

    pub(crate) fn pane_resume_summaries(&self) -> HashMap<Uuid, ProgramResumeInfo> {
        let stored = self.0.borrow();
        let mut summaries = HashMap::new();
        for (&pane, resume) in stored.program_resumes.iter() {
            if resume.matches_current_user() && !resume.argv.is_empty() {
                summaries.insert(pane, resume.summary());
            }
        }
        for (&pane, resume) in stored.plugin_resumes.iter() {
            if resume.matches_current_user() && !resume.argv.is_empty() {
                summaries.insert(pane, resume.summary());
            }
        }
        summaries
    }

    fn new(updates: watch::Sender<Stored>, flush: async_channel::Sender<()>) -> Self {
        let titles = Arc::new(HashMap::new());
        let layout = {
            let stored = updates.borrow();
            Arc::new(stored.layout.display(&titles))
        };
        let display = DisplayLayout {
            layout,
            titles,
            program_statuses: Arc::default(),
            exit_statuses: Arc::default(),
            program_resumes: Arc::default(),
            reported_directories: Arc::default(),
            execution_contexts: Arc::default(),
            user_vars: Arc::default(),
            processes: Arc::default(),
        };
        Self(updates, watch::channel(display).0, flush)
    }

    pub(crate) fn publish_display(&self, titles: &Arc<HashMap<Uuid, String>>) {
        let layout = Arc::new(self.layout().display(titles));
        let panes: std::collections::HashSet<Uuid> =
            layout.locations().map(|location| location.pane).collect();
        self.1.send_modify(|display| {
            display.layout = layout;
            display.titles = Arc::clone(titles);
            if display
                .exit_statuses
                .keys()
                .any(|pane| !panes.contains(pane))
            {
                Arc::make_mut(&mut display.exit_statuses).retain(|pane, _| panes.contains(pane));
            }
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

    pub(crate) fn publish_exit_status(&self, pane: Uuid, status: Option<TerminalExitStatus>) {
        self.1.send_modify(|display| {
            let statuses = Arc::make_mut(&mut display.exit_statuses);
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

    pub(crate) fn publish_process(&self, pane: Uuid, process: Option<TerminalProcessInfo>) {
        self.1.send_modify(|display| {
            let all_processes = Arc::make_mut(&mut display.processes);
            if let Some(process) = process {
                all_processes.insert(pane, process);
            } else {
                all_processes.remove(&pane);
            }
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

    pub(crate) fn update(&self, layout: Arc<Layout>) {
        self.0.send_if_modified(|stored| {
            let panes: std::collections::HashSet<_> =
                layout.locations().map(|location| location.pane).collect();
            if stored
                .program_resumes
                .keys()
                .any(|pane| !panes.contains(pane))
            {
                Arc::make_mut(&mut stored.program_resumes).retain(|pane, _| panes.contains(pane));
            }
            if stored
                .plugin_resumes
                .keys()
                .any(|pane| !panes.contains(pane))
            {
                Arc::make_mut(&mut stored.plugin_resumes).retain(|pane, _| panes.contains(pane));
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
            true
        });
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
    let updates = MetadataUpdates::new(updates, flush_tx.clone());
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
            flush: flush_tx,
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
                _ = flush_rx.recv() => {}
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
        4 | SCHEMA_VERSION => serde_json::from_slice::<Stored>(&bytes),
        version => bail!(
            "{name} uses unsupported layout schema {}; use a compatible Corvid version",
            version
        ),
    };
    match stored {
        Ok(mut stored) if stored.layout.validate().is_ok() && valid_program_resumes(&stored) => {
            let cleaned = corvid_core::navigation::sanitize_recent_commands(
                (*stored.recent_commands).clone(),
            );
            if cleaned != *stored.recent_commands {
                stored.recent_commands = Arc::new(cleaned);
            }
            Ok(Candidate::Valid(stored, bytes))
        }
        _ => Ok(Candidate::Damaged(bytes)),
    }
}

fn encode(stored: &Stored) -> Result<Vec<u8>> {
    stored.layout.validate()?;
    ensure!(
        valid_program_resumes(stored),
        "invalid saved program resume records"
    );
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

fn valid_program_resumes(stored: &Stored) -> bool {
    let panes: std::collections::HashSet<_> = stored
        .layout
        .locations()
        .map(|location| location.pane)
        .collect();
    stored.program_resumes.iter().all(|(pane, resume)| {
        panes.contains(pane)
            && !resume.argv.is_empty()
            && resume.argv.len() <= corvid_vt::MAX_PROGRAM_RESUME_ARGV
            && !resume
                .argv
                .iter()
                .any(|arg| arg.chars().any(char::is_control))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_core::layout::CloseTarget;

    fn sample_resume(program: &str) -> SavedProgramResume {
        SavedProgramResume {
            argv: vec![program.to_owned(), "--continue".to_owned()],
            cwd: Some("/tmp".to_owned()),
            cwd_required: true,
            owner_uid: None,
            reported_unix_secs: 1_795_543_200,
        }
    }

    #[test]
    fn program_resumes_follow_pane_identity_and_are_removed_with_the_pane() {
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let second = layout.add_tab(first.workspace, "Second".into()).unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        metadata.observe_program_resume(first, Some(sample_resume("/usr/bin/claude")));
        metadata.observe_program_resume(second, Some(sample_resume("/usr/bin/codex")));
        assert_eq!(
            metadata.saved_program_resume(first.pane).unwrap().argv[0],
            "/usr/bin/claude"
        );
        assert_eq!(
            metadata.saved_program_resume(second.pane).unwrap().argv[0],
            "/usr/bin/codex"
        );

        let mut layout = metadata.layout();
        Arc::make_mut(&mut layout)
            .close(CloseTarget::Pane(first))
            .unwrap();
        metadata.update(layout);
        assert!(metadata.saved_program_resume(first.pane).is_none());
        assert!(metadata.saved_program_resume(second.pane).is_some());
        // Late event for removed pane cannot recreate its resume entry.
        metadata.observe_program_resume(first, Some(sample_resume("/usr/bin/late")));
        assert!(metadata.saved_program_resume(first.pane).is_none());
    }

    #[test]
    fn legacy_state_with_resumes_key_loads_cleanly_and_drops_resumes_on_save() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let layout = Layout::empty_terminal();
        let pane = layout.primary().unwrap();
        let mut stored = Stored::from_layout(layout);
        Arc::make_mut(&mut stored.program_resumes)
            .insert(pane.pane, sample_resume("/usr/bin/claude"));

        let mut legacy = serde_json::to_value(Save {
            schema_version: SCHEMA_VERSION,
            stored: &stored,
        })
        .unwrap();
        legacy["resumes"] = serde_json::json!({
            pane.pane.to_string(): {
                "key": {
                    "provider": "claude",
                    "provider_session_id": "ses_legacy_ignored"
                },
                "provider_id": "claude",
                "cwd": null,
                "verified": true
            }
        });
        let bytes = serde_json::to_vec(&legacy).unwrap();
        directory.replace_private_file(STATE, &bytes).unwrap();

        let Candidate::Valid(reloaded, _) = read(&directory, STATE).unwrap() else {
            panic!("legacy state.json with resumes key should load cleanly")
        };
        assert_eq!(
            reloaded.program_resumes.get(&pane.pane),
            Some(&sample_resume("/usr/bin/claude"))
        );

        let re_encoded = encode(&reloaded).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&re_encoded).unwrap();
        assert!(value.get("resumes").is_none());
    }

    #[test]
    fn older_schemas_load_without_inventing_pane_sessions_and_unsupported_state_is_untouched() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let mut value =
            serde_json::to_value(Stored::from_layout(Layout::empty_terminal())).unwrap();
        value["schema_version"] = 4.into();
        let bytes = serde_json::to_vec(&value).unwrap();
        directory.replace_private_file(STATE, &bytes).unwrap();
        let Candidate::Valid(stored, _) = read(&directory, STATE).unwrap() else {
            panic!("schema 4 state rejected")
        };
        assert!(stored.program_resumes.is_empty());
        assert!(stored.layout.primary().is_some());

        for unsupported in [1, 2, 3, 99] {
            let bytes = format!(r#"{{"schema_version":{unsupported},"data":true}}"#).into_bytes();
            directory.replace_private_file(STATE, &bytes).unwrap();
            assert!(load(&directory).is_err());
            assert_eq!(
                directory
                    .read_private_file(STATE, MAX_BYTES)
                    .unwrap()
                    .unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn recent_commands_persist_and_sanitize_across_state_reload() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let metadata = MetadataUpdates::in_memory(Layout::empty_terminal());
        metadata.record_recent_command("core:previous-command");
        metadata.record_recent_command("core:w");
        metadata.record_recent_command("core:previous-command");
        assert_eq!(
            *metadata.recent_commands(),
            vec!["core:previous-command".to_owned(), "core:w".to_owned(),]
        );

        let mut stored = Stored::from_layout(Layout::empty_terminal());
        stored.recent_commands = Arc::new(vec![
            String::new(),
            "core:previous-command".to_owned(),
            "bad\nkey".to_owned(),
            "core:w".to_owned(),
            "core:previous-command".to_owned(),
        ]);
        let bytes = encode(&stored).unwrap();
        directory.replace_private_file(STATE, &bytes).unwrap();

        let Candidate::Valid(reloaded, _) = read(&directory, STATE).unwrap() else {
            panic!("state with recent_commands should load cleanly")
        };
        assert_eq!(
            *reloaded.recent_commands,
            vec!["core:previous-command".to_owned(), "core:w".to_owned(),]
        );
    }

    #[compio::test]
    async fn wait_saved_flushes_pending_metadata_before_debounce() {
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let directory = StateDirectory::create_all(&root.path().join("state")).unwrap();
        let lock = directory.lock_storage().unwrap();
        let (mut view, metadata, store_task) = start(directory, lock).unwrap();

        let mut layout = (*metadata.layout()).clone();
        let first = layout.primary().unwrap();
        layout
            .add_tab(first.workspace, "Second".into())
            .expect("add tab");
        metadata.update(Arc::new(layout));

        let saved = corvid_async::time::timeout(Duration::from_millis(500), view.wait_saved())
            .await
            .expect("wait_saved should flush immediately without waiting for debounce");
        assert!(saved);

        drop(metadata);
        drop(view);
        corvid_async::time::timeout(Duration::from_secs(5), store_task.finish())
            .await
            .unwrap()
            .unwrap();
    }
}
