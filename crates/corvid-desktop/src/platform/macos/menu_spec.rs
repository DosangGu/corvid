use gpui::{App, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType, actions};

actions!(
    corvid_macos,
    [
        About,
        CheckForUpdates,
        OpenSettings,
        OpenPlugins,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        NewWindow,
        NewTab,
        SplitRight,
        SplitDown,
        ClosePane,
        CloseTab,
        CloseWindow,
        Cut,
        Copy,
        Paste,
        SelectAll,
        CopyLastCommandOutput,
        SearchTerminalHistory,
        BrowseTerminalHistory,
        CommandPalette,
        PreviousTab,
        NextTab,
        RenameTab,
        ToggleZoomPane,
        IncreaseFontSize,
        DecreaseFontSize,
        ResetFontSize,
        ToggleFullScreen,
        SwitchWorkspace,
        NewWorkspace,
        RestoreWorkspaceSessions,
        ReconnectWorkspace,
        DetachWorkspace,
        DisconnectOtherClients,
        CloseWorkspace,
        Minimize,
        ZoomWindow,
        BringAllToFront,
        OpenDocumentation,
        OpenReleaseNotes,
        OpenShortcuts,
        ReportIssue,
        RevealDataFolder,
    ]
);

pub(crate) trait GlobalMenuDelegate: Clone + 'static {
    fn about(&self, cx: &mut App);
    fn check_for_updates(&self, cx: &mut App);
    fn open_settings(&self, cx: &mut App);
    fn open_plugins(&self, cx: &mut App);
    fn hide(&self, cx: &mut App);
    fn hide_other_apps(&self, cx: &mut App);
    fn unhide_other_apps(&self, cx: &mut App);
    fn quit(&self, cx: &mut App);
    fn new_window(&self, cx: &mut App);
    fn bring_all_to_front(&self, cx: &mut App);
    fn open_documentation(&self, cx: &mut App);
    fn open_release_notes(&self, cx: &mut App);
    fn open_shortcuts(&self, cx: &mut App);
    fn report_issue(&self, cx: &mut App);
    fn reveal_data_folder(&self, cx: &mut App);
}

pub(crate) fn register_global_actions<D: GlobalMenuDelegate>(delegate: D, cx: &mut App) {
    let d = delegate.clone();
    cx.on_action(move |_: &About, cx| d.about(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &CheckForUpdates, cx| d.check_for_updates(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &OpenSettings, cx| d.open_settings(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &OpenPlugins, cx| d.open_plugins(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &Hide, cx| d.hide(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &HideOthers, cx| d.hide_other_apps(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &ShowAll, cx| d.unhide_other_apps(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &Quit, cx| d.quit(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &NewWindow, cx| d.new_window(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &BringAllToFront, cx| d.bring_all_to_front(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &OpenDocumentation, cx| d.open_documentation(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &OpenReleaseNotes, cx| d.open_release_notes(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &OpenShortcuts, cx| d.open_shortcuts(cx));
    let d = delegate.clone();
    cx.on_action(move |_: &ReportIssue, cx| d.report_issue(cx));
    cx.on_action(move |_: &RevealDataFolder, cx| delegate.reveal_data_folder(cx));
}

pub(crate) fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-shift-n", NewWindow, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-x", Cut, None),
        KeyBinding::new("cmd-c", Copy, None),
        KeyBinding::new("cmd-v", Paste, None),
        KeyBinding::new("cmd-a", SelectAll, None),
        KeyBinding::new("cmd-shift-p", CommandPalette, None),
        // Register `cmd-+` before `cmd-=` so NSMenu displays `⌘+` while both trigger zoom in.
        KeyBinding::new("cmd-+", IncreaseFontSize, None),
        KeyBinding::new("cmd-=", IncreaseFontSize, None),
        KeyBinding::new("cmd--", DecreaseFontSize, None),
        KeyBinding::new("cmd-0", ResetFontSize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("cmd-m", Minimize, None),
    ]
}

pub(crate) fn build_menus() -> Vec<Menu> {
    vec![
        Menu::new("Corvid").items([
            MenuItem::action("About Corvid", About),
            MenuItem::action("Check for Updates…", CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::action("Plugins…", OpenPlugins),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Corvid", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Corvid", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Window", NewWindow),
            MenuItem::action("New Tab", NewTab),
            MenuItem::separator(),
            MenuItem::action("Split Right", SplitRight),
            MenuItem::action("Split Down", SplitDown),
            MenuItem::separator(),
            MenuItem::action("Close Pane", ClosePane),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Copy Last Command Output", CopyLastCommandOutput),
            MenuItem::separator(),
            MenuItem::action("Search Terminal History", SearchTerminalHistory),
            MenuItem::action("Browse Terminal History", BrowseTerminalHistory),
        ]),
        Menu::new("View").items([
            MenuItem::action("Command Palette…", CommandPalette),
            MenuItem::separator(),
            MenuItem::action("Previous Tab", PreviousTab),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Rename Tab…", RenameTab),
            MenuItem::separator(),
            MenuItem::action("Expand or Restore Active Pane", ToggleZoomPane),
            MenuItem::separator(),
            MenuItem::action("Increase Font Size", IncreaseFontSize),
            MenuItem::action("Decrease Font Size", DecreaseFontSize),
            MenuItem::action("Reset Font Size", ResetFontSize),
            MenuItem::separator(),
            MenuItem::action("Enter Full Screen", ToggleFullScreen),
        ]),
        Menu::new("Workspace").items([
            MenuItem::action("Switch Workspace…", SwitchWorkspace),
            MenuItem::action("New Workspace…", NewWorkspace),
            MenuItem::separator(),
            MenuItem::action("Restore Workspace Sessions…", RestoreWorkspaceSessions),
            MenuItem::action("Reconnect", ReconnectWorkspace),
            MenuItem::action("Detach", DetachWorkspace),
            MenuItem::separator(),
            MenuItem::action("Disconnect Other Clients…", DisconnectOtherClients),
            MenuItem::action("End Workspace…", CloseWorkspace),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("Bring All to Front", BringAllToFront),
        ]),
        Menu::new("Help").items([
            MenuItem::action("Corvid Documentation", OpenDocumentation),
            MenuItem::action("Release Notes", OpenReleaseNotes),
            MenuItem::separator(),
            MenuItem::action("Keyboard Shortcuts", OpenShortcuts),
            MenuItem::separator(),
            MenuItem::action("Report an Issue…", ReportIssue),
            MenuItem::action("Reveal Data Folder in Finder", RevealDataFolder),
        ]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Keystroke;

    fn menu_item_titles(menu: &Menu) -> Vec<&str> {
        menu.items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.as_ref()),
                MenuItem::SystemMenu(os_menu) => Some(os_menu.name.as_ref()),
                MenuItem::Submenu(submenu) => Some(submenu.name.as_ref()),
                MenuItem::Separator => None,
            })
            .collect()
    }

    #[test]
    fn builds_seven_macos_menus_with_expected_structure_and_os_bindings() {
        let menus = build_menus();
        let names: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(
            names,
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

        assert_eq!(
            menu_item_titles(&menus[0]),
            vec![
                "About Corvid",
                "Check for Updates…",
                "Settings…",
                "Plugins…",
                "Services",
                "Hide Corvid",
                "Hide Others",
                "Show All",
                "Quit Corvid",
            ]
        );
        assert!(matches!(
            menus[0].items[6],
            MenuItem::SystemMenu(ref os_menu) if os_menu.menu_type == SystemMenuType::Services
        ));

        assert_eq!(
            menu_item_titles(&menus[1]),
            vec![
                "New Window",
                "New Tab",
                "Split Right",
                "Split Down",
                "Close Pane",
                "Close Tab",
                "Close Window",
            ]
        );

        assert_eq!(
            menu_item_titles(&menus[2]),
            vec![
                "Cut",
                "Copy",
                "Paste",
                "Select All",
                "Copy Last Command Output",
                "Search Terminal History",
                "Browse Terminal History",
            ]
        );
        for (index, expected) in [
            (0, OsAction::Cut),
            (1, OsAction::Copy),
            (2, OsAction::Paste),
            (3, OsAction::SelectAll),
        ] {
            assert!(matches!(
                menus[2].items[index],
                MenuItem::Action {
                    os_action: Some(actual),
                    ..
                } if actual == expected
            ));
        }

        assert_eq!(
            menu_item_titles(&menus[3]),
            vec![
                "Command Palette…",
                "Previous Tab",
                "Next Tab",
                "Rename Tab…",
                "Expand or Restore Active Pane",
                "Increase Font Size",
                "Decrease Font Size",
                "Reset Font Size",
                "Enter Full Screen",
            ]
        );

        assert_eq!(
            menu_item_titles(&menus[4]),
            vec![
                "Switch Workspace…",
                "New Workspace…",
                "Restore Workspace Sessions…",
                "Reconnect",
                "Detach",
                "Disconnect Other Clients…",
                "End Workspace…",
            ]
        );

        assert_eq!(
            menu_item_titles(&menus[5]),
            vec!["Minimize", "Zoom", "Bring All to Front"]
        );

        assert_eq!(
            menu_item_titles(&menus[6]),
            vec![
                "Corvid Documentation",
                "Release Notes",
                "Keyboard Shortcuts",
                "Report an Issue…",
                "Reveal Data Folder in Finder",
            ]
        );
    }

    #[test]
    fn key_bindings_require_command_modifier_and_preserve_terminal_input() {
        let bindings = key_bindings();
        assert!(!bindings.is_empty());

        for binding in &bindings {
            assert_eq!(binding.keystrokes().len(), 1);
            let stroke = &binding.keystrokes()[0];
            assert!(
                stroke.modifiers().platform,
                "macOS menu binding {stroke:?} must include Cmd (platform) modifier"
            );
        }

        for protected in [
            "ctrl-]",
            "ctrl-c",
            "ctrl-a",
            "ctrl-w",
            "ctrl-h",
            "ctrl-m",
            "ctrl-f",
            "ctrl-p",
            "ctrl-v",
            "ctrl-x",
            "alt-b",
            "cmd-_",
            "ctrl-shift-c",
            "ctrl-shift-v",
        ] {
            let stroke = Keystroke::parse(protected).expect("valid test keystroke");
            assert!(
                bindings
                    .iter()
                    .all(|binding| !binding.keystrokes()[0].inner().eq(&stroke)),
                "protected terminal keystroke {protected} must not be bound by macOS menu bar"
            );
        }
    }
}
