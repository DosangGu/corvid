use super::super::*;

impl WorkspaceView {
    pub(super) fn status_message(&self, ui: Option<&Ui>) -> Option<String> {
        if self.host_switch.is_some() {
            return Some("Switching connection…".into());
        }
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        ui_status_message(ui?)
    }

    pub(super) fn status_bar(
        &self,
        message: String,
        reconnect: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .px(ui_px(12.))
            .py(ui_px(5.))
            .bg(rgb(PANEL))
            .text_size(ui_px(12.))
            .text_color(rgb(TEXT))
            .flex()
            .items_center()
            .justify_between()
            .gap(ui_px(8.))
            .child(message)
            .when(reconnect, |row| {
                let theme = cx
                    .global::<crate::config::appearance::Appearance>()
                    .palette();
                row.child(
                    button("reconnect-ssh", "Reconnect", true, theme).on_click(
                        cx.listener(|view, _, window, cx| view.reconnect_ssh(window, cx)),
                    ),
                )
            })
    }
}

fn ui_status_message(ui: &Ui) -> Option<String> {
    if ui.connected && ui.inventory_offline {
        return Some("Workspace updates stopped. The terminal is still connected.".into());
    }
    if ui.connected && !ui.inventory_ready {
        return Some("Syncing workspaces…".into());
    }
    if ui.connected && ui.changing {
        return Some("Updating terminal view…".into());
    }
    if ui.restore_results.iter().any(|result| {
        result.location == ui.selected
            && result
                .error
                .as_ref()
                .is_some_and(|error| error.message == ui.message)
    }) {
        return None;
    }
    if !ui.connected || (!ui.message.is_empty() && ui.message != "Attached to Corvid daemon") {
        return Some(ui.message.clone());
    }
    None
}

#[cfg(test)]
pub(super) fn test_ui(connected: bool, direct_mode: bool, message: &str) -> Ui {
    Ui {
        restore_supported: false,
        recovery_supported: false,
        restore_results: Vec::new(),
        restore_unavailable: false,
        naming_supported: true,
        split_target_supported: true,
        create_view_agent_supported: false,
        create_view_launch_supported: false,
        command_history_supported: false,
        host_id: None,
        epoch: None,
        endpoint: None,
        terminal_id: None,
        selected: None,
        inventory: None,
        inventory_ready: true,
        message: message.into(),
        connected,
        changing: false,
        close_supported: true,
        restart_supported: true,
        reorder_supported: false,
        tab_preview_supported: false,
        session_clients_supported: false,
        closed_view: false,
        reconnecting: false,
        ssh_offline: false,
        reconnect_target: None,
        inventory_offline: false,
        remote_host: None,
        daemon_upgrade_available: None,
        direct_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_status_message_hides_connected_daemon_and_direct_idle_messages() {
        assert_eq!(
            ui_status_message(&test_ui(true, false, "Attached to Corvid daemon")),
            None
        );
        assert_eq!(ui_status_message(&test_ui(true, true, "")), None);
        assert_eq!(
            ui_status_message(&test_ui(true, true, "Temporary warning")),
            Some("Temporary warning".into())
        );
        assert_eq!(
            ui_status_message(&test_ui(false, true, "Direct terminal closed.")),
            Some("Direct terminal closed.".into())
        );

        let mut reconnecting = test_ui(
            false,
            false,
            "Reconnecting to the existing Corvid terminal…",
        );
        reconnecting.reconnecting = true;
        assert_eq!(
            ui_status_message(&reconnecting),
            Some("Reconnecting to the existing Corvid terminal…".into())
        );
    }
}
