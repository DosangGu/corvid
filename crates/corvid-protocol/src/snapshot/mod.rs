//! Atomic snapshot and incremental watch assembly, validation, and projection.
//!
//! Validation enforces layout and entity invariants before exposing a cache:
//! split nodes must not carry `plugin_pane` or `saved_snapshot_unix_secs`,
//! plugin panes must not have live `TerminalState` or resume/snapshot metadata,
//! and failed deltas leave the previously published cache intact. Snapshots
//! never carry raw PTY bytes, prompts, credentials, or `OSC7577_TOKEN`.

mod cache;
pub mod project;
mod validate;

use crate::wire::snapshot_entity::Body;
use crate::wire::{EntityKind, EntityRef, SnapshotEntity};

/// Capability advertising one-shot consistent snapshots (`GetSnapshot`).
pub const SNAPSHOT_CAPABILITY: &str = "snapshot.v1";
/// Capability advertising atomic snapshot-plus-delta watches (`SnapshotWatch`).
pub const WATCH_CAPABILITY: &str = "snapshot_watch.v1";

impl crate::wire::ClientState {
    pub fn active_selection(&self) -> Option<&crate::wire::ViewSelection> {
        self.pane_writer_view
            .as_ref()
            .and_then(|view| view.selection.as_ref())
    }

    pub fn active_terminal(&self) -> Option<&str> {
        self.pane_writer_view
            .as_ref()
            .map(|view| view.terminal_id.as_str())
    }

    pub fn active_viewport(&self) -> Option<&crate::wire::Viewport> {
        self.pane_writer_view
            .as_ref()
            .and_then(|view| view.viewport.as_ref())
    }
}
pub const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHUNK_ENTITIES: usize = 256;
pub const MAX_SNAPSHOT_CHUNKS: u32 = 4096;

pub use cache::{Snapshot, SnapshotAssembler, SynchronizedSnapshot};
pub use project::{
    ProjectedLocation, ProjectedTerminal, SnapshotProjection, project_entities, project_snapshot,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntityKey {
    pub kind: i32,
    pub id: String,
}

impl EntityKey {
    pub fn from_entity(entity: &SnapshotEntity) -> Option<Self> {
        let (kind, id) = match entity.body.as_ref()? {
            Body::Workspace(item) => (EntityKind::Workspace, &item.workspace_id),
            Body::Terminal(item) => (EntityKind::Terminal, &item.terminal_id),
            Body::Client(item) => (EntityKind::Client, &item.client_id),
        };
        Some(Self {
            kind: kind as i32,
            id: id.clone(),
        })
    }

    pub fn from_reference(reference: &EntityRef) -> Self {
        Self {
            kind: reference.kind,
            id: reference.id.clone(),
        }
    }

    pub fn reference(&self) -> EntityRef {
        EntityRef {
            kind: self.kind,
            id: self.id.clone(),
        }
    }
}
