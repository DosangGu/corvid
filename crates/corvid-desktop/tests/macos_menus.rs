#[cfg(target_os = "macos")]
#[allow(dead_code, unused_imports)]
#[path = "../src/platform/macos/menu_spec.rs"]
mod menu_spec;

// AppKit must initialize on the process main thread, not a Rust test worker.
#[cfg(target_os = "macos")]
fn main() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{Action, App};
    use menu_spec::GlobalMenuDelegate;

    #[derive(Clone, Default)]
    struct RecordingDelegate {
        calls: Rc<RefCell<Vec<&'static str>>>,
    }

    impl RecordingDelegate {
        fn record(&self, name: &'static str) {
            self.calls.borrow_mut().push(name);
        }
    }

    impl GlobalMenuDelegate for RecordingDelegate {
        fn about(&self, _cx: &mut App) {
            self.record("about");
        }
        fn check_for_updates(&self, _cx: &mut App) {
            self.record("check_for_updates");
        }
        fn open_settings(&self, _cx: &mut App) {
            self.record("open_settings");
        }
        fn open_plugins(&self, _cx: &mut App) {
            self.record("open_plugins");
        }
        fn hide(&self, _cx: &mut App) {
            self.record("hide");
        }
        fn hide_other_apps(&self, _cx: &mut App) {
            self.record("hide_other_apps");
        }
        fn unhide_other_apps(&self, _cx: &mut App) {
            self.record("unhide_other_apps");
        }
        fn quit(&self, _cx: &mut App) {
            self.record("quit");
        }
        fn new_window(&self, _cx: &mut App) {
            self.record("new_window");
        }
        fn bring_all_to_front(&self, _cx: &mut App) {
            self.record("bring_all_to_front");
        }
        fn open_documentation(&self, _cx: &mut App) {
            self.record("open_documentation");
        }
        fn open_release_notes(&self, _cx: &mut App) {
            self.record("open_release_notes");
        }
        fn open_shortcuts(&self, _cx: &mut App) {
            self.record("open_shortcuts");
        }
        fn report_issue(&self, _cx: &mut App) {
            self.record("report_issue");
        }
        fn reveal_data_folder(&self, _cx: &mut App) {
            self.record("reveal_data_folder");
        }
    }

    let delegate = RecordingDelegate::default();
    let calls = Rc::clone(&delegate.calls);

    gpui_platform::headless().run(move |cx| {
        menu_spec::register_global_actions(delegate, cx);
        cx.bind_keys(menu_spec::key_bindings());
        cx.set_menus(menu_spec::build_menus());

        let menu_names: Vec<String> = cx
            .get_menus()
            .expect("menus registered")
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect();
        assert_eq!(
            menu_names,
            vec![
                "Corvid",
                "File",
                "Edit",
                "View",
                "Workspace",
                "Window",
                "Help",
            ]
        );

        let tier1: [&dyn Action; 15] = [
            &menu_spec::About,
            &menu_spec::CheckForUpdates,
            &menu_spec::OpenSettings,
            &menu_spec::OpenPlugins,
            &menu_spec::Hide,
            &menu_spec::HideOthers,
            &menu_spec::ShowAll,
            &menu_spec::Quit,
            &menu_spec::NewWindow,
            &menu_spec::BringAllToFront,
            &menu_spec::OpenDocumentation,
            &menu_spec::OpenReleaseNotes,
            &menu_spec::OpenShortcuts,
            &menu_spec::ReportIssue,
            &menu_spec::RevealDataFolder,
        ];
        for action in tier1 {
            assert!(
                cx.is_action_available(action),
                "global action {} must stay enabled with zero windows",
                action.name()
            );
        }

        let disabled_without_window: [&dyn Action; 31] = [
            &menu_spec::CloseWindow,
            &menu_spec::Minimize,
            &menu_spec::ZoomWindow,
            &menu_spec::ToggleFullScreen,
            &menu_spec::IncreaseFontSize,
            &menu_spec::DecreaseFontSize,
            &menu_spec::ResetFontSize,
            &menu_spec::NewTab,
            &menu_spec::SplitRight,
            &menu_spec::SplitDown,
            &menu_spec::ClosePane,
            &menu_spec::CloseTab,
            &menu_spec::Cut,
            &menu_spec::Copy,
            &menu_spec::Paste,
            &menu_spec::SelectAll,
            &menu_spec::CopyLastCommandOutput,
            &menu_spec::SearchTerminalHistory,
            &menu_spec::BrowseTerminalHistory,
            &menu_spec::CommandPalette,
            &menu_spec::PreviousTab,
            &menu_spec::NextTab,
            &menu_spec::RenameTab,
            &menu_spec::ToggleZoomPane,
            &menu_spec::SwitchWorkspace,
            &menu_spec::NewWorkspace,
            &menu_spec::RestoreWorkspaceSessions,
            &menu_spec::ReconnectWorkspace,
            &menu_spec::DetachWorkspace,
            &menu_spec::DisconnectOtherClients,
            &menu_spec::CloseWorkspace,
        ];
        for action in disabled_without_window {
            assert!(
                !cx.is_action_available(action),
                "window/workspace/control action {} must be disabled with zero windows",
                action.name()
            );
        }

        cx.dispatch_action(&menu_spec::About);
        assert_eq!(calls.borrow().as_slice(), &["about"]);

        println!(
            "PASS macOS: 7-menu bar registration, zero-window Tier 1 vs Tier 2/3/4 availability, and global dispatch"
        );
        cx.quit();
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {}
