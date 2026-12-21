use gpui::{Div, ParentElement, Styled, div, rgb};

use super::settings_page;
use crate::config::appearance::{TERMINAL_SHORTCUTS, ThemePalette, ui_px};
use crate::config::shortcuts::COMMAND_PALETTE_SHORTCUT;

pub(super) fn shortcuts(theme: ThemePalette) -> Div {
    use corvid_core::navigation::WorkspaceCommand;
    let keys = std::iter::once((COMMAND_PALETTE_SHORTCUT.into(), "Open command palette"))
        .chain(
            WorkspaceCommand::ALL
                .into_iter()
                .map(|command| (format!("Ctrl+] → {}", command.key()), command.label())),
        )
        .chain([
            ("Ctrl+] → t → r".into(), "Rename tab"),
            ("Ctrl+] → Arrow".into(), "Focus a neighboring pane"),
            (
                if cfg!(target_os = "macos") {
                    "Cmd+C / Cmd+V".into()
                } else {
                    "Ctrl+Shift+C / Ctrl+Shift+V".into()
                },
                "Copy / paste",
            ),
            (
                TERMINAL_SHORTCUTS.into(),
                "Adjust / reset terminal font size",
            ),
            #[cfg(target_os = "macos")]
            ("Cmd+,".into(), "Open settings"),
            ("Esc".into(), "Close a menu or settings"),
        ]);
    settings_page("Shortcuts").children(keys.into_iter().map(|(key, label)| {
        div()
            .flex()
            .justify_between()
            .gap(ui_px(12.))
            .text_size(ui_px(13.))
            .child(label)
            .child(div().text_color(rgb(theme.muted)).child(key))
    }))
}
