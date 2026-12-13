use super::super::*;
use corvid_core::rename::{RenameOutcome, RenameState};
use gpui::{MouseButton, Subscription};

use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};

pub(in crate::workspace) struct NameDraft {
    state: RenameState,
    revision: u64,
    input: Entity<TextInput>,
    _sub: Subscription,
}

impl NameDraft {
    pub(in crate::workspace) fn is_composing(&self, cx: &App) -> bool {
        self.input.read(cx).is_composing()
    }
}

impl WorkspaceView {
    pub(in crate::workspace) fn open_naming(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let (ui, revision) = session.ui_with_revision();
        if !ui.can_write() || ui.changing || !ui.inventory_ready {
            return;
        }
        let Some(selected) = ui.selected.as_ref() else {
            return;
        };
        let Some(tab) = ui
            .inventory
            .as_ref()
            .and_then(|inventory| {
                inventory
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.workspace_id == selected.workspace_id)
            })
            .and_then(|workspace| {
                workspace
                    .tabs
                    .iter()
                    .find(|tab| tab.tab_id == selected.tab_id)
            })
        else {
            return;
        };
        let state = RenameState::new(&tab.label, tab.manual_name.as_deref());
        let initial_text = state.text().to_owned();
        let input = cx.new(|cx| {
            let mut input = TextInput::new(
                TextInputOptions {
                    placeholder: "Tab name".into(),
                    max_bytes: 1024,
                    filter: InputFilter::CleanTitle,
                    height: Some(ui_px(38.)),
                    ..Default::default()
                },
                window,
                cx,
            );
            input.set_text(initial_text, cx);
            input.select_all(cx);
            input.focus(window, cx);
            input
        });
        let _sub = cx.subscribe_in(
            &input,
            window,
            |view, input, event, window, cx| match event {
                TextInputEvent::Changed { .. } => {
                    let text = input.read(cx).text().to_owned();
                    if let Some(draft) = &mut view.naming {
                        draft.state.replace(&text);
                    }
                }
                TextInputEvent::Submit => view.save_name(false, window, cx),
                TextInputEvent::Cleared | TextInputEvent::Focus => {}
            },
        );
        self.clear_overlays(cx);
        self.naming = Some(NameDraft {
            state,
            revision,
            input,
            _sub,
        });
        cx.notify();
    }

    fn save_name(&mut self, automatic: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.naming.take()
            && let Some(session) = &self.session
        {
            let outcome = if automatic {
                RenameOutcome::ResetAutomatic
            } else {
                draft.state.submit()
            };
            match outcome {
                RenameOutcome::Unchanged => {}
                RenameOutcome::SetManual(name) => session.rename_tab(name, draft.revision),
                RenameOutcome::ResetAutomatic => session.rename_tab(String::new(), draft.revision),
            }
        }
        self.dismiss_overlay(window, cx);
    }

    pub(in crate::workspace) fn naming_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = &self.naming else {
            return;
        };
        if draft.is_composing(cx) {
            return;
        }
        if shortcuts::key(&event.keystroke) == "escape" {
            self.dismiss_overlay(window, cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(in crate::workspace) fn naming_panel(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let draft = self.naming.as_ref().expect("name editor is open");
        let panel = div()
            .id("rename-view")
            .occlude()
            .relative()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(ui_px(440.))
            .p(ui_px(16.))
            .gap(ui_px(12.))
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .rounded_md()
            .text_color(rgb(theme.text))
            .child(div().text_size(ui_px(18.)).child("Rename tab"))
            .child(draft.input.clone())
            .child(
                div()
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child("Enter saves · Esc cancels · Empty name restores automatic titles"),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        button(
                            "automatic-title",
                            "Use automatic title",
                            false,
                            cx.global::<crate::config::appearance::Appearance>()
                                .palette(),
                        )
                        .on_click(
                            cx.listener(|view, _, window, cx| view.save_name(true, window, cx)),
                        ),
                    )
                    .child(
                        button(
                            "save-title",
                            "Save name",
                            true,
                            cx.global::<crate::config::appearance::Appearance>()
                                .palette(),
                        )
                        .on_click(
                            cx.listener(|view, _, window, cx| view.save_name(false, window, cx)),
                        ),
                    ),
            );
        self.overlay(panel, false, cx)
    }
}

#[cfg(test)]
mod tests {
    use corvid_core::rename::{RenameOutcome, RenameState};

    #[test]
    fn unchanged_draft_preserves_automatic_and_manual_tabs() {
        let auto_state = RenameState::new("Pane 1", None);
        assert_eq!(auto_state.submit(), RenameOutcome::Unchanged);

        let mut manual_state = RenameState::new("Release notes", Some("Release notes"));
        assert_eq!(manual_state.submit(), RenameOutcome::Unchanged);
        manual_state.replace("v2");
        assert_eq!(manual_state.submit(), RenameOutcome::SetManual("v2".into()));
    }
}
