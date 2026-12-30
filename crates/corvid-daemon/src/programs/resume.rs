use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Duration;
use std::time::Instant;

use corvid_vt::{ProgramResumeEvent, ProgramResumeRecord};
use uuid::Uuid;

use crate::sync::metadata::SavedProgramResume;

/// Grace period before clearing an OSC 7577 record after its owning PID exits
/// while the PTY remains alive (per OSC 7577 rev 0.6, 1-2 seconds protects
/// against logout/shutdown exit ordering races).
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const OWNER_EXIT_GRACE: Duration = Duration::from_secs(2);
const MAX_RECORDS_PER_TERMINAL: usize = 16;

#[derive(Clone, Debug)]
struct LiveOwnerRecord {
    record: ProgramResumeRecord,
    owner_uid: Option<u32>,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    birth: Option<u64>,
    os_cwd: Option<PathBuf>,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    exited_at: Option<Instant>,
    order: u64,
}

#[derive(Clone, Debug)]
struct PluginOwnerLiveness {
    plugin_id: String,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pid: u32,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    birth: Option<u64>,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    exited_at: Option<Instant>,
}

#[derive(Default)]
struct TerminalResumeState {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    pty_root_pid: Option<u32>,
    records: HashMap<u32, LiveOwnerRecord>,
    plugin_owner: Option<PluginOwnerLiveness>,
}

/// Native daemon-side manager for authenticated OSC 7577 program resume records.
///
/// Tracks per-terminal owners, validates Unix UID ownership and process
/// hierarchy (preferring ancestors over descendants), captures OS-verified
/// working directories when the report omits `cwd`, and sweeps exited owners
/// after [`OWNER_EXIT_GRACE`] while the PTY remains alive.
#[derive(Default)]
pub(crate) struct ProgramResumeTracker {
    terminals: HashMap<Uuid, TerminalResumeState>,
    next_order: u64,
}

impl ProgramResumeTracker {
    pub(crate) fn register_terminal(&mut self, terminal_id: Uuid, pty_root_pid: Option<u32>) {
        self.terminals.entry(terminal_id).or_default().pty_root_pid = pty_root_pid;
    }

    pub(crate) fn has_records(&self, terminal_id: Uuid) -> bool {
        self.terminals
            .get(&terminal_id)
            .is_some_and(|state| !state.records.is_empty() || state.plugin_owner.is_some())
    }

    pub(crate) fn set_plugin_owner(
        &mut self,
        terminal_id: Uuid,
        plugin_id: String,
        pid: u32,
        now: Instant,
    ) {
        let state = self.terminals.entry(terminal_id).or_default();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let (birth, exited_at) = match crate::process::inspect_program_owner(pid) {
            Ok(owner) => (Some(owner.birth.wire_value()), None),
            Err(crate::process::OwnerLookupError::Gone) => (None, state.pty_root_pid.map(|_| now)),
            Err(crate::process::OwnerLookupError::Unavailable) => (None, None),
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let (birth, exited_at) = {
            let _ = now;
            (None, None)
        };
        state.plugin_owner = Some(PluginOwnerLiveness {
            plugin_id,
            pid,
            birth,
            exited_at,
        });
    }

    pub(crate) fn clear_plugin_owner(
        &mut self,
        terminal_id: Uuid,
        expected_plugin_id: Option<&str>,
    ) {
        if let Some(state) = self.terminals.get_mut(&terminal_id)
            && state
                .plugin_owner
                .as_ref()
                .is_some_and(|owner| expected_plugin_id.is_none_or(|p| owner.plugin_id == p))
        {
            state.plugin_owner = None;
        }
    }

    /// Applies one authenticated OSC 7577 event from `corvid-vt`.
    ///
    /// Returns `Some(next_saved)` when the terminal's winning persisted record
    /// changed (or became `None`), and `None` when the event had no persisted
    /// effect (e.g. suppressed by nested remote context).
    pub(crate) fn apply_event(
        &mut self,
        terminal_id: Uuid,
        event: ProgramResumeEvent,
        is_nested_remote: bool,
        fallback_cwd: Option<&PathBuf>,
        now: Instant,
    ) -> Option<Option<SavedProgramResume>> {
        let state = self.terminals.entry(terminal_id).or_default();
        match event {
            ProgramResumeEvent::Reported(record) => {
                if is_nested_remote {
                    return None;
                }
                let current_uid = current_user_uid();
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                let (birth, os_cwd, exited_at) =
                    match crate::process::inspect_program_owner(record.pid) {
                        Ok(owner) => {
                            let same_uid = match (owner.uid, current_uid) {
                                (Some(owner_uid), Some(expected_uid)) => owner_uid == expected_uid,
                                _ => true,
                            };
                            if !owner.same_user || !same_uid {
                                // Reject reports owned by a different user and drop
                                // any existing record for that owner PID.
                                state.records.remove(&record.pid);
                                return Some(select_winner(&state.records));
                            }
                            (Some(owner.birth.wire_value()), owner.cwd, None)
                        }
                        Err(crate::process::OwnerLookupError::Gone) => {
                            // On a real live PTY, a PID that is already gone starts
                            // the 2s grace timer; synthetic unit tests without a PTY
                            // PID keep the record live.
                            let exited_at = state.pty_root_pid.map(|_| now);
                            (None, None, exited_at)
                        }
                        Err(crate::process::OwnerLookupError::Unavailable) => (None, None, None),
                    };
                #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                let (birth, os_cwd, exited_at) = {
                    let _ = now;
                    (None, None, None)
                };

                let resolved_os_cwd = os_cwd.or_else(|| fallback_cwd.cloned());
                self.next_order = self.next_order.wrapping_add(1).max(1);
                let order = self.next_order;

                if !state.records.contains_key(&record.pid)
                    && state.records.len() >= MAX_RECORDS_PER_TERMINAL
                    && let Some(&oldest_pid) = state
                        .records
                        .iter()
                        .min_by_key(|(_, entry)| entry.order)
                        .map(|(pid, _)| pid)
                {
                    state.records.remove(&oldest_pid);
                }

                state.records.insert(
                    record.pid,
                    LiveOwnerRecord {
                        record,
                        owner_uid: current_uid,
                        birth,
                        os_cwd: resolved_os_cwd,
                        exited_at,
                        order,
                    },
                );
                Some(select_winner(&state.records))
            }
            ProgramResumeEvent::Cleared { pid, .. } | ProgramResumeEvent::Rejected { pid, .. } => {
                if is_nested_remote {
                    return None;
                }
                state.records.remove(&pid);
                Some(select_winner(&state.records))
            }
        }
    }

    /// Checks live owners for `terminal_id` and evicts any whose process has
    /// been gone for at least [`OWNER_EXIT_GRACE`] while the PTY remains alive.
    pub(crate) fn sweep_exited_owners(
        &mut self,
        terminal_id: Uuid,
        now: Instant,
    ) -> Option<Option<SavedProgramResume>> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let state = self.terminals.get_mut(&terminal_id)?;
            if state.records.is_empty() || state.pty_root_pid.is_none() {
                return None;
            }
            let mut removed_any = false;
            state.records.retain(|&pid, entry| {
                let alive = crate::process::is_same_live_process(pid, entry.birth);
                if alive {
                    entry.exited_at = None;
                    return true;
                }
                let exited_at = *entry.exited_at.get_or_insert(now);
                if now.duration_since(exited_at) >= OWNER_EXIT_GRACE {
                    removed_any = true;
                    false
                } else {
                    true
                }
            });
            removed_any.then(|| select_winner(&state.records))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (terminal_id, now);
            None
        }
    }

    /// Checks the tracked `owner_pid` for a plugin-registered resume and returns
    /// `Some(plugin_id)` when it has been gone for at least [`OWNER_EXIT_GRACE`]
    /// while the PTY remains alive.
    pub(crate) fn sweep_exited_plugin_owner(
        &mut self,
        terminal_id: Uuid,
        now: Instant,
    ) -> Option<String> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let state = self.terminals.get_mut(&terminal_id)?;
            state.pty_root_pid?;
            let owner = state.plugin_owner.as_mut()?;
            if crate::process::is_same_live_process(owner.pid, owner.birth) {
                owner.exited_at = None;
                return None;
            }
            let exited_at = *owner.exited_at.get_or_insert(now);
            if now.duration_since(exited_at) >= OWNER_EXIT_GRACE {
                let plugin_id = owner.plugin_id.clone();
                state.plugin_owner = None;
                Some(plugin_id)
            } else {
                None
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (terminal_id, now);
            None
        }
    }

    /// Drops in-memory state when a terminal closes.
    ///
    /// Returns `true` when the persisted OSC 7577 / plugin resume records for this
    /// pane should also be cleared (i.e. normal clean exit with code 0 and no signal).
    pub(crate) fn terminal_closed(&mut self, terminal_id: Uuid, clean_exit: bool) -> bool {
        let had = self.terminals.remove(&terminal_id);
        clean_exit
            && had.is_some_and(|state| !state.records.is_empty() || state.plugin_owner.is_some())
    }
}

fn select_winner(records: &HashMap<u32, LiveOwnerRecord>) -> Option<SavedProgramResume> {
    if records.is_empty() {
        return None;
    }
    let candidates: Vec<&LiveOwnerRecord> = records.values().collect();
    // Prefer an ancestor owner over any of its descendants (OSC 7577 rev 0.6).
    let preferred: Vec<&LiveOwnerRecord> = {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let non_descendants: Vec<&LiveOwnerRecord> = candidates
                .iter()
                .copied()
                .filter(|candidate| {
                    !candidates.iter().any(|other| {
                        other.record.pid != candidate.record.pid
                            && crate::process::is_ancestor(other.record.pid, candidate.record.pid)
                    })
                })
                .collect();
            if non_descendants.is_empty() {
                candidates
            } else {
                non_descendants
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            candidates
        }
    };

    let winner = preferred.into_iter().max_by_key(|entry| entry.order)?;
    let (cwd, cwd_required) = match &winner.record.cwd {
        Some(explicit) => (Some(explicit.clone()), true),
        None => (
            winner
                .os_cwd
                .as_ref()
                .and_then(|path| path.to_str().map(str::to_owned)),
            false,
        ),
    };
    Some(SavedProgramResume {
        argv: winner.record.argv.clone(),
        cwd,
        cwd_required,
        owner_uid: winner.owner_uid,
        reported_unix_secs: winner.record.reported_unix_secs,
    })
}

fn current_user_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_persists_clears_and_ignores_nested_remote() {
        let mut tracker = ProgramResumeTracker::default();
        let term = Uuid::new_v4();
        let now = Instant::now();

        // Nested remote report is ignored.
        let ignored = tracker.apply_event(
            term,
            ProgramResumeEvent::Reported(ProgramResumeRecord {
                pid: 42,
                reported_unix_secs: 1_795_543_200,
                argv: vec!["claude".into(), "--resume".into(), "ses_1".into()],
                cwd: Some("/tmp/proj".into()),
            }),
            true,
            None,
            now,
        );
        assert!(ignored.is_none());

        // Local report marks cwd_required=true when explicit cwd is provided.
        let saved = tracker
            .apply_event(
                term,
                ProgramResumeEvent::Reported(ProgramResumeRecord {
                    pid: std::process::id(),
                    reported_unix_secs: 1_795_543_200,
                    argv: vec![
                        "/usr/local/bin/claude".into(),
                        "--resume".into(),
                        "ses_1".into(),
                    ],
                    cwd: Some("/tmp/proj".into()),
                }),
                false,
                None,
                now,
            )
            .flatten()
            .expect("saved resume");
        assert!(saved.cwd_required);
        assert_eq!(saved.cwd.as_deref(), Some("/tmp/proj"));

        // Clear removes the record.
        let cleared = tracker.apply_event(
            term,
            ProgramResumeEvent::Cleared {
                pid: std::process::id(),
                reported_unix_secs: 1_795_543_201,
            },
            false,
            None,
            now,
        );
        assert_eq!(cleared, Some(None));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn sweeps_gone_owner_only_after_grace_window() {
        let mut tracker = ProgramResumeTracker::default();
        let term = Uuid::new_v4();
        let t0 = Instant::now();

        // Register a live PTY root PID so OS owner sweeping is active.
        tracker.register_terminal(term, Some(std::process::id()));
        // Report using a nonexistent PID (very high value).
        let dead_pid = u32::MAX - 1;
        let saved = tracker
            .apply_event(
                term,
                ProgramResumeEvent::Reported(ProgramResumeRecord {
                    pid: dead_pid,
                    reported_unix_secs: 1_795_543_200,
                    argv: vec!["nvim".into()],
                    cwd: None,
                }),
                false,
                Some(&PathBuf::from("/tmp")),
                t0,
            )
            .flatten()
            .expect("saved during grace window");
        assert!(!saved.cwd_required);
        assert_eq!(saved.cwd.as_deref(), Some("/tmp"));

        // Before 2s grace window: record survives.
        assert!(
            tracker
                .sweep_exited_owners(term, t0 + Duration::from_secs(1))
                .is_none()
        );
        // After 2s grace window: record is evicted.
        assert_eq!(
            tracker.sweep_exited_owners(term, t0 + Duration::from_secs(3)),
            Some(None)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn plugin_owner_liveness_sweeps_only_after_grace_window() {
        let mut tracker = ProgramResumeTracker::default();
        let term = Uuid::new_v4();
        let t0 = Instant::now();

        tracker.register_terminal(term, Some(std::process::id()));
        tracker.set_plugin_owner(term, "corvid.ai-agents".into(), u32::MAX - 1, t0);
        assert!(tracker.has_records(term));

        assert_eq!(
            tracker.sweep_exited_plugin_owner(term, t0 + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            tracker.sweep_exited_plugin_owner(term, t0 + Duration::from_secs(3)),
            Some("corvid.ai-agents".to_owned())
        );
        assert!(!tracker.has_records(term));
    }
}
