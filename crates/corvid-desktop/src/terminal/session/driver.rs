use std::sync::Arc;

use anyhow::Result;
use corvid_async::oneshot;

use super::model::Ui;
use super::state::Shared;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DriverCapabilities {
    pub(super) restore_supported: bool,
    pub(super) recovery_supported: bool,
    pub(super) naming_supported: bool,
    pub(super) split_target_supported: bool,
    pub(super) create_view_agent_supported: bool,
    pub(super) create_view_launch_supported: bool,
    pub(super) command_history_supported: bool,
    pub(super) close_supported: bool,
    pub(super) restart_supported: bool,
    pub(super) reorder_supported: bool,
    pub(super) tab_preview_supported: bool,
    pub(super) session_clients_supported: bool,
}

impl DriverCapabilities {
    pub(super) fn from_daemon_session(capabilities: &[String], recovery_supported: bool) -> Self {
        let has = |name: &str| capabilities.iter().any(|cap| cap == name);
        Self {
            restore_supported: has(corvid_protocol::RESTORE_AGENTS_CAPABILITY),
            recovery_supported,
            naming_supported: has(corvid_protocol::VIEW_TITLES_CAPABILITY),
            split_target_supported: has(corvid_protocol::WORKSPACE_UI_CAPABILITY),
            create_view_agent_supported: has(corvid_protocol::CREATE_VIEW_AGENT_CAPABILITY),
            create_view_launch_supported: has(corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY),
            command_history_supported: has(corvid_protocol::COMMAND_HISTORY_CAPABILITY),
            close_supported: has(corvid_protocol::CLOSE_VIEW_CAPABILITY),
            restart_supported: has(corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY),
            reorder_supported: has(corvid_protocol::REORDER_TAB_CAPABILITY),
            tab_preview_supported: has(corvid_protocol::TAB_PREVIEW_CAPABILITY),
            session_clients_supported: has(corvid_protocol::SESSION_CLIENTS_CAPABILITY),
        }
    }

    pub(super) fn apply_to(self, ui: &mut Ui) {
        ui.restore_supported = self.restore_supported;
        ui.recovery_supported = self.recovery_supported;
        ui.naming_supported = self.naming_supported;
        ui.split_target_supported = self.split_target_supported;
        ui.create_view_agent_supported = self.create_view_agent_supported;
        ui.create_view_launch_supported = self.create_view_launch_supported;
        ui.command_history_supported = self.command_history_supported;
        ui.close_supported = self.close_supported;
        ui.restart_supported = self.restart_supported;
        ui.reorder_supported = self.reorder_supported;
        ui.tab_preview_supported = self.tab_preview_supported;
        ui.session_clients_supported = self.session_clients_supported;
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct DriverExit {
    pub(super) closed_view: bool,
    pub(super) ssh_offline: bool,
    pub(super) restore_unavailable: bool,
    pub(super) message: String,
}

impl DriverExit {
    pub(super) fn apply_to(self, ui: &mut Ui) {
        ui.connected = false;
        ui.reconnecting = false;
        ui.changing = false;
        ui.inventory_ready = false;
        ui.inventory_offline = false;
        ui.closed_view |= self.closed_view;
        ui.ssh_offline = self.ssh_offline;
        ui.restore_unavailable = self.restore_unavailable;
        ui.message = self.message;
    }
}

#[derive(Clone)]
pub(super) struct DriverSink(pub(super) Arc<Shared>);

impl DriverSink {
    pub(super) fn apply_capabilities(&self, capabilities: DriverCapabilities) {
        self.0.update_ui(move |ui| capabilities.apply_to(ui));
    }

    pub(super) fn evict_panes(&self, panes: &[String]) {
        self.0.evict_panes(panes);
    }

    pub(super) fn evict_all_images(&self) {
        self.0.evict_all_images();
    }
}

pub(super) trait SessionDriver {
    fn capabilities(&self) -> DriverCapabilities;

    async fn run(&mut self, sink: &DriverSink, stopped: oneshot::Receiver<bool>) -> Result<String>;

    fn exit_state(&self, result: Result<String>) -> DriverExit;
}

pub(super) async fn execute<D: SessionDriver>(
    mut driver: D,
    shared: &Arc<Shared>,
    stopped: oneshot::Receiver<bool>,
) {
    let sink = DriverSink(Arc::clone(shared));
    sink.apply_capabilities(driver.capabilities());
    let result = driver.run(&sink, stopped).await;
    sink.evict_all_images();
    let exit = driver.exit_state(result);
    shared.update_ui(move |ui| exit.apply_to(ui));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::session::model::{Destination, Inventory};

    #[test]
    fn capabilities_from_daemon_session_and_apply_to_ui() {
        let caps = DriverCapabilities::from_daemon_session(
            &[
                corvid_protocol::RESTORE_AGENTS_CAPABILITY.into(),
                corvid_protocol::CLOSE_VIEW_CAPABILITY.into(),
                corvid_protocol::TAB_PREVIEW_CAPABILITY.into(),
            ],
            true,
        );
        assert!(caps.restore_supported);
        assert!(caps.recovery_supported);
        assert!(caps.close_supported);
        assert!(caps.tab_preview_supported);
        assert!(!caps.restart_supported);

        let mut ui = Ui::initial(&Destination::Local);
        caps.apply_to(&mut ui);
        assert!(ui.restore_supported);
        assert!(ui.recovery_supported);
        assert!(ui.close_supported);
        assert!(ui.tab_preview_supported);
        assert!(!ui.restart_supported);
    }

    #[test]
    fn driver_exit_preserves_inventory_and_accumulates_closed_view() {
        let mut ui = Ui::initial(&Destination::Local);
        ui.connected = true;
        ui.reconnecting = true;
        ui.changing = true;
        ui.inventory_ready = true;
        ui.inventory_offline = true;
        ui.inventory = Some(Arc::new(Inventory::default()));
        ui.closed_view = true;

        DriverExit {
            closed_view: false,
            ssh_offline: true,
            restore_unavailable: true,
            message: "offline".into(),
        }
        .apply_to(&mut ui);

        assert!(!ui.connected);
        assert!(!ui.reconnecting);
        assert!(!ui.changing);
        assert!(!ui.inventory_ready);
        assert!(!ui.inventory_offline);
        assert!(ui.inventory.is_some());
        assert!(ui.closed_view);
        assert!(ui.ssh_offline);
        assert!(ui.restore_unavailable);
        assert_eq!(ui.message, "offline");
    }
}
