use corvid_core::layout::Location;
use corvid_protocol::wire::{
    AgentRestoreMode, PaneRestoreResult, PaneRestoreStatus, RestoreWorkspace, WorkspaceRestored,
};
use uuid::Uuid;

use super::{ProtocolFault, Registry, Reply, Workspaces};
use crate::projection;

pub(super) struct Attempt;

impl Workspaces {
    /// Report current live or empty pane state for workspace restoration.
    pub(crate) async fn restore_workspace(
        &self,
        request: &RestoreWorkspace,
        _request_id: &str,
    ) -> Reply<WorkspaceRestored> {
        let invalid =
            || ProtocolFault::new("InvalidMessage", "invalid workspace restoration request");
        let workspace = parse_id(&request.workspace_id).ok_or_else(invalid)?;
        let pane = request
            .pane_id
            .as_deref()
            .map(|id| parse_id(id).ok_or_else(invalid))
            .transpose()?;
        let mode = AgentRestoreMode::try_from(request.mode).map_err(|_| invalid())?;
        if mode == AgentRestoreMode::Unspecified {
            return Err(invalid());
        }
        self.transaction(move |registry, _| {
            registry.sweep();
            let layout = registry.metadata.layout();
            let locations: Vec<_> = layout
                .locations()
                .filter(|location| {
                    location.workspace == workspace && pane.is_none_or(|pane| location.pane == pane)
                })
                .collect();
            if locations.is_empty() {
                return Err(super::target_gone());
            }
            let panes = locations
                .into_iter()
                .map(|location| registry.restore_result(location))
                .collect();
            Ok(WorkspaceRestored { panes })
        })
        .await
    }
}

impl Registry {
    pub(super) fn attach_recovery(&self, _location: Location) -> Option<PaneRestoreResult> {
        None
    }

    fn restore_result(&self, location: Location) -> PaneRestoreResult {
        if self.has_live_at(location) {
            let mut result = pane_result(location, PaneRestoreStatus::Existing);
            result.terminal_id = self
                .terminals
                .iter()
                .find_map(|(id, current)| (*current == location).then(|| id.to_string()));
            return result;
        }
        pane_result(location, PaneRestoreStatus::Empty)
    }
}

fn parse_id(id: &str) -> Option<Uuid> {
    Uuid::parse_str(id).ok().filter(|id| !id.is_nil())
}

fn pane_result(location: Location, status: PaneRestoreStatus) -> PaneRestoreResult {
    PaneRestoreResult {
        location: Some(projection::selection(location)),
        status: status as i32,
        ..Default::default()
    }
}
