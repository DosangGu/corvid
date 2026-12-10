use gpui::{Div, ParentElement, Styled, div};

use super::{SettingsView, settings_page};
use crate::appearance::ui_px;

impl SettingsView {
    pub(super) fn about_settings(&self) -> Div {
        settings_page("About").child(
            div()
                .flex()
                .flex_col()
                .gap(ui_px(12.))
                .child(self.update.clone()),
        )
    }
}
