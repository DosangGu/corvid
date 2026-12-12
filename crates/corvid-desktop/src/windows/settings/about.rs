use gpui::{Div, ParentElement, Styled, div};

use super::{SettingsView, settings_page};
use crate::config::appearance::{ThemePalette, ui_px};

impl SettingsView {
    pub(super) fn about_settings(&self, _theme: ThemePalette) -> Div {
        settings_page("About").child(
            div()
                .flex()
                .flex_col()
                .gap(ui_px(12.))
                .child(self.update.clone()),
        )
    }
}
