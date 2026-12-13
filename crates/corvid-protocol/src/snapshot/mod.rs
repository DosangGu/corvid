mod cache;
pub mod project;
mod validate;

use crate::wire::snapshot_entity::Body;
use crate::wire::{EntityKind, EntityRef, SnapshotEntity};

pub const SNAPSHOT_CAPABILITY: &str = "snapshot.v1";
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
    ProjectedAttention, ProjectedLocation, ProjectedTerminal, SnapshotProjection, project_entities,
    project_snapshot,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntityKey {
    pub kind: i32,
    pub id: String,
    pub terminal_id: Option<String>,
}

impl EntityKey {
    pub fn from_entity(entity: &SnapshotEntity) -> Option<Self> {
        let (kind, id, terminal_id) = match entity.body.as_ref()? {
            Body::Workspace(item) => (EntityKind::Workspace, &item.workspace_id, None),
            Body::Terminal(item) => (EntityKind::Terminal, &item.terminal_id, None),
            Body::Client(item) => (EntityKind::Client, &item.client_id, None),
            Body::Attention(item) => (
                EntityKind::Attention,
                &item.attention_id,
                Some(&item.terminal_id),
            ),
        };
        Some(Self {
            kind: kind as i32,
            id: id.clone(),
            terminal_id: terminal_id.cloned(),
        })
    }

    pub fn from_reference(reference: &EntityRef) -> Self {
        Self {
            kind: reference.kind,
            id: reference.id.clone(),
            terminal_id: reference.terminal_id.clone(),
        }
    }

    pub fn reference(&self) -> EntityRef {
        EntityRef {
            kind: self.kind,
            id: self.id.clone(),
            terminal_id: self.terminal_id.clone(),
        }
    }
}
