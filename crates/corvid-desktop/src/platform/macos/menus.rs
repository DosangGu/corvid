use crate::config::appearance::{self, Change, Scope};
use crate::windows::DesktopWindows;
use crate::windows::settings::SettingsPage;
use gpui::{App, Div, Stateful, prelude::*};

use super::menu_spec::{
    CloseWindow, DecreaseFontSize, GlobalMenuDelegate, IncreaseFontSize, Minimize, ResetFontSize,
    ToggleFullScreen, ZoomWindow, build_menus, key_bindings, register_global_actions,
};

const DOCUMENTATION_URL: &str = "https://github.com/DosangGu/corvid/blob/main/docs/README.md";
const ISSUE_REPORT_URL: &str = "https://github.com/DosangGu/corvid/issues/new/choose";

unsafe extern "C" {
    fn corvid_desktop_bring_all_to_front();
    fn corvid_desktop_configure_macos_menus();
}

#[derive(Clone)]
struct DesktopMenuDelegate {
    windows: DesktopWindows,
}

impl GlobalMenuDelegate for DesktopMenuDelegate {
    fn about(&self, cx: &mut App) {
        let origin = self.windows.active_workspace_origin(cx);
        if let Err(error) = self.windows.open_settings(SettingsPage::About, origin, cx) {
            eprintln!("Could not open Corvid About: {error:#}");
        }
        cx.activate(true);
    }

    fn check_for_updates(&self, cx: &mut App) {
        let origin = self.windows.active_workspace_origin(cx);
        if let Err(error) = self.windows.check_for_updates(origin, cx) {
            eprintln!("Could not check for updates: {error:#}");
        }
        cx.activate(true);
    }

    fn open_settings(&self, cx: &mut App) {
        let origin = self.windows.active_workspace_origin(cx);
        if let Err(error) =
            self.windows
                .focus_or_open_settings(SettingsPage::Connections, origin, cx)
        {
            eprintln!("Could not open Corvid Settings: {error:#}");
        }
        cx.activate(true);
    }

    fn open_plugins(&self, cx: &mut App) {
        let origin = self.windows.active_workspace_origin(cx);
        if let Err(error) = self.windows.open_plugins(origin, cx) {
            eprintln!("Could not open Corvid Plugins: {error:#}");
        }
        cx.activate(true);
    }

    fn hide(&self, cx: &mut App) {
        cx.hide();
    }

    fn hide_other_apps(&self, cx: &mut App) {
        cx.hide_other_apps();
    }

    fn unhide_other_apps(&self, cx: &mut App) {
        cx.unhide_other_apps();
    }

    fn quit(&self, cx: &mut App) {
        self.windows.quit(cx);
    }

    fn new_window(&self, cx: &mut App) {
        self.windows.new_window(cx, |error, _| {
            eprintln!("Could not open Desktop window: {error:#}");
        });
        cx.activate(true);
    }

    fn bring_all_to_front(&self, _cx: &mut App) {
        // SAFETY: GPUI dispatches global menu actions on the AppKit main thread.
        unsafe { corvid_desktop_bring_all_to_front() };
    }

    fn open_documentation(&self, cx: &mut App) {
        cx.open_url(DOCUMENTATION_URL);
    }

    fn open_release_notes(&self, cx: &mut App) {
        cx.open_url(corvid_update::RELEASES);
    }

    fn open_shortcuts(&self, cx: &mut App) {
        let origin = self.windows.active_workspace_origin(cx);
        if let Err(error) = self
            .windows
            .open_settings(SettingsPage::Shortcuts, origin, cx)
        {
            eprintln!("Could not open Keyboard Shortcuts: {error:#}");
        }
        cx.activate(true);
    }

    fn report_issue(&self, cx: &mut App) {
        cx.open_url(ISSUE_REPORT_URL);
    }

    fn reveal_data_folder(&self, cx: &mut App) {
        cx.reveal_path(&self.windows.0.state_dir);
    }
}

pub fn menus(windows: &DesktopWindows, cx: &mut App) {
    register_global_actions(
        DesktopMenuDelegate {
            windows: windows.clone(),
        },
        cx,
    );
    cx.bind_keys(key_bindings());
    cx.set_menus(build_menus());
    // SAFETY: called on the main thread after `cx.set_menus()` installs `NSApp.mainMenu`.
    unsafe { corvid_desktop_configure_macos_menus() };
}

pub(crate) fn attach_window_actions(root: Stateful<Div>, windows: DesktopWindows) -> Stateful<Div> {
    let close_windows = windows.clone();
    root.on_action(move |_: &CloseWindow, window, cx| {
        close_windows.close_window(window, cx);
    })
    .on_action(|_: &Minimize, window, _| window.minimize_window())
    .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
    .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
    .on_action(|_: &IncreaseFontSize, window, cx| {
        appearance::adjust(Scope::Terminal, Change::Increase, window, cx);
    })
    .on_action(|_: &DecreaseFontSize, window, cx| {
        appearance::adjust(Scope::Terminal, Change::Decrease, window, cx);
    })
    .on_action(|_: &ResetFontSize, window, cx| {
        appearance::adjust(Scope::Terminal, Change::Reset, window, cx);
    })
}
