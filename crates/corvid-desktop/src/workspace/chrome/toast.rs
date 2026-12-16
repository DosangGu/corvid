use super::super::*;

const INFO_TOAST_DURATION: Duration = Duration::from_secs(4);
const ERROR_TOAST_DURATION: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workspace) enum ToastKind {
    Info,
    Progress,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workspace) enum ToastSource {
    LocalError,
    Session,
}

pub(in crate::workspace) struct WorkspaceToast {
    id: u64,
    message: String,
    kind: ToastKind,
    source: ToastSource,
    _timer: Option<Task<()>>,
}

pub(in crate::workspace) fn session_toast_message(ui: &Ui) -> Option<String> {
    if !ui.connected {
        return None;
    }
    if ui.message.is_empty() || ui.message == "Attached to Corvid daemon" {
        return None;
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
    Some(ui.message.clone())
}

pub(in crate::workspace) fn classify_session_toast(message: &str) -> ToastKind {
    if message.ends_with('…') {
        ToastKind::Progress
    } else if message == "No other clients in this session." || message.starts_with("Disconnected ")
    {
        ToastKind::Info
    } else {
        ToastKind::Error
    }
}

fn toast_duration(kind: ToastKind) -> Option<Duration> {
    match kind {
        ToastKind::Info => Some(INFO_TOAST_DURATION),
        ToastKind::Error => Some(ERROR_TOAST_DURATION),
        ToastKind::Progress => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToastSlot {
    Connection,
    RestoreErrors,
    LegacyHost,
    Transient,
}

pub(super) fn visible_toast_slots(
    switcher_open: bool,
    showing_placeholder: bool,
    has_connection: bool,
    has_restore_errors: bool,
    has_legacy_host: bool,
    has_transient: bool,
) -> Vec<ToastSlot> {
    if switcher_open {
        return Vec::new();
    }
    let mut slots = Vec::with_capacity(4);
    if !showing_placeholder && has_connection {
        slots.push(ToastSlot::Connection);
    }
    if has_restore_errors {
        slots.push(ToastSlot::RestoreErrors);
    }
    if has_legacy_host {
        slots.push(ToastSlot::LegacyHost);
    }
    if !showing_placeholder && has_transient {
        slots.push(ToastSlot::Transient);
    }
    slots
}

fn toast_stack_top(rem: gpui::Pixels, macos: bool) -> gpui::Pixels {
    let toolbar = rem * (40. / 16.);
    let toolbar = if macos {
        toolbar.max(gpui::px(40.))
    } else {
        toolbar
    };
    toolbar + rem * (10. / 16.)
}

pub(super) fn toast_card(
    id: &'static str,
    border_color: u32,
    theme: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .max_w(ui_px(420.))
        .px(ui_px(12.))
        .py(ui_px(9.))
        .rounded_md()
        .bg(rgb(theme.active_surface))
        .border_1()
        .border_color(rgb(border_color))
        .shadow_md()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub(super) fn toast_dot(color: u32) -> Div {
    div()
        .w(ui_px(7.))
        .h(ui_px(7.))
        .mt(ui_px(5.))
        .rounded_full()
        .flex_none()
        .bg(rgb(color))
}

pub(super) fn toast_dismiss_button(id: &'static str, theme: ThemePalette) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px(ui_px(5.))
        .rounded_md()
        .text_size(ui_px(14.))
        .text_color(rgb(theme.muted))
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(theme.border)).text_color(rgb(theme.text)))
        .child("×")
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub(super) fn toast_action_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    emphasize: bool,
    theme: ThemePalette,
) -> Stateful<Div> {
    button(id, label, emphasize, theme)
        .bg(rgb(theme.panel))
        .text_color(rgb(if emphasize { theme.text } else { theme.muted }))
        .border_1()
        .border_color(rgb(if emphasize {
            theme.active_border
        } else {
            theme.border
        }))
}

impl WorkspaceView {
    pub(in crate::workspace) fn set_error(
        &mut self,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        self.error = Some(message.clone());
        self.show_toast(message, ToastKind::Error, ToastSource::LocalError, cx);
    }

    pub(in crate::workspace) fn clear_error(&mut self) {
        self.error = None;
        if self
            .toast
            .as_ref()
            .is_some_and(|toast| toast.source == ToastSource::LocalError)
        {
            self.toast = None;
        }
    }

    pub(in crate::workspace) fn show_toast(
        &mut self,
        message: String,
        kind: ToastKind,
        source: ToastSource,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        let id = self.toast_seq;
        let timer = toast_duration(kind).map(|duration| {
            cx.spawn(async move |view, cx| {
                cx.background_executor().timer(duration).await;
                let _ = view.update(cx, |view, cx| {
                    if view.toast.as_ref().is_some_and(|toast| toast.id == id) {
                        view.toast = None;
                        if source == ToastSource::LocalError
                            && view.session.as_ref().is_some_and(|s| s.ui().connected)
                        {
                            view.error = None;
                        }
                        cx.notify();
                    }
                });
            })
        });
        self.toast = Some(WorkspaceToast {
            id,
            message,
            kind,
            source,
            _timer: timer,
        });
        cx.notify();
    }

    pub(in crate::workspace) fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        if let Some(toast) = self.toast.take() {
            if toast.source == ToastSource::LocalError {
                self.error = None;
            }
            cx.notify();
        }
    }

    pub(in crate::workspace) fn sync_session_toast(&mut self, ui: &Ui, cx: &mut Context<Self>) {
        let next = session_toast_message(ui);
        if next == self.last_ui_message {
            return;
        }
        self.last_ui_message = next.clone();
        match next {
            Some(message) => {
                let kind = classify_session_toast(&message);
                self.show_toast(message, kind, ToastSource::Session, cx);
            }
            None => {
                if self
                    .toast
                    .as_ref()
                    .is_some_and(|toast| toast.source == ToastSource::Session)
                {
                    self.toast = None;
                }
            }
        }
    }

    pub(super) fn toast_view(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let toast = self.toast.as_ref()?;
        let theme = cx.global::<Appearance>().palette();
        let (border_color, dot_color) = match toast.kind {
            ToastKind::Error => (theme.attention, theme.attention),
            ToastKind::Info | ToastKind::Progress => (theme.active_border, theme.accent),
        };
        Some(
            toast_card("workspace-toast", border_color, theme)
                .flex()
                .items_start()
                .gap(ui_px(10.))
                .child(toast_dot(dot_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(ui_px(12.))
                        .text_color(rgb(theme.text))
                        .child(toast.message.clone()),
                )
                .child(
                    toast_dismiss_button("dismiss-workspace-toast", theme)
                        .on_click(cx.listener(|view, _, _, cx| view.dismiss_toast(cx))),
                ),
        )
    }

    pub(super) fn toast_stack(
        &self,
        ui: Option<&Ui>,
        showing_placeholder: bool,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self.switcher_open {
            return None;
        }
        let mut connection = (!showing_placeholder)
            .then(|| self.connection_toast(ui, cx))
            .flatten();
        let mut restore = ui.and_then(|ui| self.restore_errors_toast(ui, cx));
        let mut legacy = ui.and_then(|ui| self.legacy_host_toast(ui, cx));
        let mut transient = (!showing_placeholder)
            .then(|| self.toast_view(cx))
            .flatten();
        let slots = visible_toast_slots(
            self.switcher_open,
            showing_placeholder,
            connection.is_some(),
            restore.is_some(),
            legacy.is_some(),
            transient.is_some(),
        );
        if slots.is_empty() {
            return None;
        }
        let cards = slots.into_iter().filter_map(|slot| match slot {
            ToastSlot::Connection => connection.take(),
            ToastSlot::RestoreErrors => restore.take(),
            ToastSlot::LegacyHost => legacy.take(),
            ToastSlot::Transient => transient.take(),
        });
        let top = toast_stack_top(
            cx.global::<Appearance>().rem_size(),
            cfg!(target_os = "macos"),
        );
        Some(
            div()
                .id("workspace-toast-stack")
                .absolute()
                .top(top)
                .right(ui_px(14.))
                .flex()
                .flex_col()
                .items_end()
                .gap(ui_px(8.))
                .children(cards),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::banners::test_ui;
    use super::*;

    #[test]
    fn session_toast_filters_idle_disconnected_and_pane_restore_messages() {
        assert_eq!(
            session_toast_message(&test_ui(true, false, "Attached to Corvid daemon")),
            None
        );
        assert_eq!(session_toast_message(&test_ui(true, true, "")), None);
        assert_eq!(
            session_toast_message(&test_ui(false, true, "Direct terminal closed.")),
            None
        );
        assert_eq!(
            session_toast_message(&test_ui(true, true, "Temporary warning")),
            Some("Temporary warning".into())
        );

        let selected = ViewSelection {
            workspace_id: "w1".into(),
            tab_id: "t1".into(),
            pane_id: "p1".into(),
        };
        let mut restore_ui = test_ui(true, false, "Agent exit 1");
        restore_ui.selected = Some(selected.clone());
        restore_ui.restore_results = vec![corvid_protocol::wire::PaneRestoreResult {
            location: Some(selected),
            error: Some(corvid_protocol::wire::RpcError {
                message: "Agent exit 1".into(),
                ..Default::default()
            }),
            ..Default::default()
        }];
        assert_eq!(session_toast_message(&restore_ui), None);
    }

    #[test]
    fn session_toast_classification_distinguishes_progress_info_and_errors() {
        assert_eq!(
            classify_session_toast("Upgrading the local Corvid daemon…"),
            ToastKind::Progress
        );
        assert_eq!(
            classify_session_toast("No other clients in this session."),
            ToastKind::Info
        );
        assert_eq!(
            classify_session_toast("Disconnected one other client."),
            ToastKind::Info
        );
        assert_eq!(
            classify_session_toast("Disconnected 3 other clients."),
            ToastKind::Info
        );
        assert_eq!(
            classify_session_toast("Failed to rename tab"),
            ToastKind::Error
        );
    }

    #[test]
    fn visible_toast_slots_enforces_priority_placeholder_and_switcher_rules() {
        assert_eq!(
            visible_toast_slots(false, false, true, true, true, true),
            vec![
                ToastSlot::Connection,
                ToastSlot::RestoreErrors,
                ToastSlot::LegacyHost,
                ToastSlot::Transient,
            ]
        );
        assert_eq!(
            visible_toast_slots(false, true, true, true, true, true),
            vec![ToastSlot::RestoreErrors, ToastSlot::LegacyHost]
        );
        assert!(visible_toast_slots(true, false, true, true, true, true).is_empty());
    }

    #[test]
    fn toast_stack_top_tracks_toolbar_height_and_macos_minimum() {
        let rem_80 = gpui::px(16. * 0.8);
        let rem_100 = gpui::px(16.);
        let rem_140 = gpui::px(16. * 1.4);

        assert_eq!(toast_stack_top(rem_80, true), gpui::px(48.));
        assert_eq!(toast_stack_top(rem_100, true), gpui::px(50.));
        assert_eq!(toast_stack_top(rem_140, true), gpui::px(70.));

        assert_eq!(toast_stack_top(rem_80, false), gpui::px(40.));
        assert_eq!(toast_stack_top(rem_100, false), gpui::px(50.));
        assert_eq!(toast_stack_top(rem_140, false), gpui::px(70.));
    }
}
