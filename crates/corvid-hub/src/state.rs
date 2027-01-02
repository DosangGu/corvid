//! Multi-host Hub state tables and secret-free terminal projections.
//!
//! Tracks up to `MAX_HOSTS` hosts and `MAX_TERMINALS_PER_HOST` panes per host.
//! Entries are keyed by `(host_id, epoch, pane_id)` so both live PTYs
//! (`is_live = true`) and empty rebooted panes retaining persisted resume
//! metadata (`is_live = false`, `terminal_id = None`) are projected uniformly.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::extract::HostSnapshot;

/// Maximum number of hosts tracked concurrently by a single Hub instance.
pub const MAX_HOSTS: usize = 32;
/// Maximum number of terminal/pane records retained per tracked host.
pub const MAX_TERMINALS_PER_HOST: usize = 256;

/// Transport synchronization state reported for a tracked daemon host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnectionState {
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

/// Summary metadata for a daemon host registered with the Hub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub host_id: Uuid,
    pub label: String,
    pub epoch: Option<Uuid>,
    pub sequence: u64,
    pub connection: HostConnectionState,
}

/// Exact live terminal target addressed by safe focus actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HubTerminalTarget {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
}

/// Stable Hub key identifying a live or resumable empty pane within an epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HubTerminalKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub pane_id: Uuid,
}

/// Normalized, secret-free terminal/pane observation projected onto `HubTopic::Terminals`.
#[derive(Clone, Debug, PartialEq)]
pub struct HubTerminalRecord {
    pub key: HubTerminalKey,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub terminal_id: Option<Uuid>,
    pub workspace_label: Option<String>,
    pub pane_title: Option<String>,
    pub is_live: bool,
    pub program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub program_resume: Option<corvid_protocol::wire::ProgramResumeInfo>,
    pub reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    pub execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub user_vars: Vec<corvid_protocol::wire::UserVar>,
    pub program_status_observed_unix_ms: Option<u64>,
    pub last_input_unix_ms: Option<u64>,
    pub last_notification: Option<corvid_protocol::wire::TerminalNotificationObservation>,
    pub process: Option<corvid_protocol::wire::TerminalProcessInfo>,
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum HubEvent {
    HostStateChanged(HostRecord),
    TerminalUpserted(HubTerminalRecord),
    TerminalRemoved(HubTerminalKey),
}

#[derive(Default)]
pub struct HubState {
    hosts: BTreeMap<Uuid, HostRecord>,
    terminals: BTreeMap<HubTerminalKey, HubTerminalRecord>,
}

impl HubState {
    pub fn upsert_host_snapshot(
        &mut self,
        host_id: Uuid,
        label: String,
        snapshot: HostSnapshot,
    ) -> Vec<HubEvent> {
        let mut events = Vec::new();
        let next_host = HostRecord {
            host_id,
            label,
            epoch: Some(snapshot.epoch),
            sequence: snapshot.sequence,
            connection: HostConnectionState::Ready,
        };
        if self.hosts.get(&host_id) != Some(&next_host) {
            if self.hosts.len() < MAX_HOSTS || self.hosts.contains_key(&host_id) {
                self.hosts.insert(host_id, next_host.clone());
                events.push(HubEvent::HostStateChanged(next_host));
            } else {
                return events;
            }
        }

        let removed_terminals: Vec<HubTerminalKey> = self
            .terminals
            .keys()
            .filter(|key| key.host_id == host_id && !snapshot.terminals.contains_key(key))
            .copied()
            .collect();
        for key in removed_terminals {
            self.terminals.remove(&key);
            events.push(HubEvent::TerminalRemoved(key));
        }

        for (key, record) in snapshot.terminals.into_iter().take(MAX_TERMINALS_PER_HOST) {
            if self.terminals.get(&key) != Some(&record) {
                self.terminals.insert(key, record.clone());
                events.push(HubEvent::TerminalUpserted(record));
            }
        }

        events
    }

    pub fn set_host_connection(
        &mut self,
        host_id: Uuid,
        label: String,
        state: HostConnectionState,
    ) -> Vec<HubEvent> {
        let mut events = Vec::new();
        let next_host = match self.hosts.get(&host_id) {
            Some(existing) => HostRecord {
                host_id,
                label,
                epoch: existing.epoch,
                sequence: existing.sequence,
                connection: state,
            },
            None => HostRecord {
                host_id,
                label,
                epoch: None,
                sequence: 0,
                connection: state,
            },
        };
        if self.hosts.get(&host_id) != Some(&next_host)
            && (self.hosts.len() < MAX_HOSTS || self.hosts.contains_key(&host_id))
        {
            self.hosts.insert(host_id, next_host.clone());
            events.push(HubEvent::HostStateChanged(next_host));
        }
        events
    }

    pub fn remove_host(&mut self, host_id: Uuid) -> Vec<HubEvent> {
        let mut events = Vec::new();
        if let Some(mut record) = self.hosts.remove(&host_id) {
            record.connection = HostConnectionState::Offline;
            events.push(HubEvent::HostStateChanged(record));
        }
        let removed_terminals: Vec<HubTerminalKey> = self
            .terminals
            .keys()
            .filter(|key| key.host_id == host_id)
            .copied()
            .collect();
        for key in removed_terminals {
            self.terminals.remove(&key);
            events.push(HubEvent::TerminalRemoved(key));
        }
        events
    }

    pub fn hosts(&self) -> Vec<HostRecord> {
        self.hosts.values().cloned().collect()
    }

    pub fn terminals(&self, host_filter: Option<Uuid>) -> Vec<HubTerminalRecord> {
        self.terminals
            .values()
            .filter(|record| host_filter.is_none_or(|host| record.key.host_id == host))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_record(
        host_id: Uuid,
        epoch: Uuid,
        pane_id: Uuid,
        terminal_id: Uuid,
        app: &str,
        observed_unix_ms: u64,
    ) -> HubTerminalRecord {
        HubTerminalRecord {
            key: HubTerminalKey {
                host_id,
                epoch,
                pane_id,
            },
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            terminal_id: Some(terminal_id),
            workspace_label: Some("main".to_owned()),
            pane_title: Some("demo".to_owned()),
            is_live: true,
            program_status: Some(corvid_protocol::wire::ProgramStatus {
                app: app.to_owned(),
                ..Default::default()
            }),
            program_resume: None,
            reported_directory: None,
            execution_context: None,
            user_vars: Vec::new(),
            program_status_observed_unix_ms: Some(observed_unix_ms),
            last_input_unix_ms: None,
            last_notification: None,
            process: None,
        }
    }

    #[test]
    fn multi_host_diffing_is_idempotent_and_handles_epoch_changes() {
        let mut hub = HubState::default();
        let host_a = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let epoch_a1 = Uuid::new_v4();
        let epoch_b1 = Uuid::new_v4();
        let pane_a = Uuid::new_v4();
        let pane_b = Uuid::new_v4();
        let term_a = Uuid::new_v4();
        let term_b = Uuid::new_v4();

        let a_rec = terminal_record(host_a, epoch_a1, pane_a, term_a, "aider", 100);
        let events = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a1,
                sequence: 10,
                terminals: BTreeMap::from([(a_rec.key, a_rec.clone())]),
            },
        );
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], HubEvent::HostStateChanged(_)));
        assert!(matches!(events[1], HubEvent::TerminalUpserted(_)));

        // Re-ingesting identical snapshot emits no events.
        let empty = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a1,
                sequence: 10,
                terminals: BTreeMap::from([(a_rec.key, a_rec.clone())]),
            },
        );
        assert!(empty.is_empty());

        // Host B ingest + host filter query.
        let b_rec = terminal_record(host_b, epoch_b1, pane_b, term_b, "claude", 200);
        hub.upsert_host_snapshot(
            host_b,
            "beta".to_owned(),
            HostSnapshot {
                epoch: epoch_b1,
                sequence: 3,
                terminals: BTreeMap::from([(b_rec.key, b_rec.clone())]),
            },
        );
        assert_eq!(hub.hosts().len(), 2);
        assert_eq!(hub.terminals(None).len(), 2);
        assert_eq!(hub.terminals(Some(host_a)), vec![a_rec.clone()]);
        assert_eq!(hub.terminals(Some(host_b)), vec![b_rec.clone()]);

        // Epoch rotation on host A removes old terminal and inserts new one.
        let epoch_a2 = Uuid::new_v4();
        let a_rec_v2 = terminal_record(host_a, epoch_a2, pane_a, term_a, "aider", 300);
        let events = hub.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a2,
                sequence: 1,
                terminals: BTreeMap::from([(a_rec_v2.key, a_rec_v2.clone())]),
            },
        );
        assert!(events.contains(&HubEvent::TerminalRemoved(a_rec.key)));
        assert!(events.contains(&HubEvent::TerminalUpserted(a_rec_v2)));

        // Removing a host emits HostStateChanged(Offline) as well as removing its terminals.
        let remove_events = hub.remove_host(host_b);
        assert!(remove_events.iter().any(|ev| matches!(
            ev,
            HubEvent::HostStateChanged(rec)
                if rec.host_id == host_b && rec.connection == HostConnectionState::Offline
        )));
        assert!(remove_events.contains(&HubEvent::TerminalRemoved(b_rec.key)));
    }
}
