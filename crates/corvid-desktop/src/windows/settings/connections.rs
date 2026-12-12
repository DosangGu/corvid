use gpui::{Context, Div, ParentElement, Styled, div};

use super::{SettingsView, settings_page};
use crate::config::appearance::ui_px;

impl SettingsView {
    pub(super) fn connections_section(&self, cx: &mut Context<Self>) -> Div {
        let Some(ws) = self.live_origin().and_then(|o| o.view.upgrade()) else {
            return settings_page("Connections")
                .child(div().text_size(ui_px(13.)).child("No workspace window."));
        };
        let alias_input = self.alias_input.clone();
        ws.update(cx, |ws, cx| ws.connections_ui(alias_input, cx))
    }
}
