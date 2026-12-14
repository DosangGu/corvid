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
            div()
                .id("workspace-toast")
                .occlude()
                .absolute()
                .bottom(ui_px(14.))
                .right(ui_px(14.))
                .max_w(ui_px(420.))
                .flex()
                .items_start()
                .gap(ui_px(10.))
                .px(ui_px(12.))
                .py(ui_px(9.))
                .rounded_md()
                .bg(rgb(theme.active_surface))
                .border_1()
                .border_color(rgb(border_color))
                .shadow_md()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .w(ui_px(7.))
                        .h(ui_px(7.))
                        .mt(ui_px(5.))
                        .rounded_full()
                        .flex_none()
                        .bg(rgb(dot_color)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(ui_px(12.))
                        .text_color(rgb(theme.text))
                        .child(toast.message.clone()),
                )
                .child(
                    div()
                        .id("dismiss-workspace-toast")
                        .flex_none()
                        .px(ui_px(5.))
                        .rounded_md()
                        .text_size(ui_px(14.))
                        .text_color(rgb(theme.muted))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgb(theme.border)).text_color(rgb(theme.text)))
                        .child("×")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, _, cx| view.dismiss_toast(cx))),
                ),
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
}
