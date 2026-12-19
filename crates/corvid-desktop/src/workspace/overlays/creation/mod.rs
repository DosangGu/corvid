use corvid_async::{mpsc, watch};
use corvid_protocol::wire::{
    BrowseDirectories, DirectoryEntry, DirectoryListing, WorkspaceCreation,
};
use gpui::{Focusable as _, Keystroke, MouseButton, ScrollHandle, Subscription};

use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};

use super::super::*;
use super::switcher::machine_label;
use crate::connection::daemon_prompt::{Prompt, Prompts};

const MAX_PATH: usize = 4096;
const RECENT_LIMIT: usize = 5;

mod browser;

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Folder,
    Folders,
    Name,
}

#[derive(Default)]
pub(in crate::workspace) struct Text {
    value: String,
    composing: bool,
}

impl Text {
    fn set(&mut self, value: String) {
        let mut clamped: String = value
            .chars()
            .filter(|ch| !ch.is_control())
            .scan(0usize, |len, ch| {
                *len += ch.len_utf8();
                (*len <= MAX_PATH).then_some(ch)
            })
            .collect();
        clamped.shrink_to_fit();
        *self = Self {
            value: clamped,
            composing: false,
        };
    }
}

#[derive(Clone)]
struct Prepared {
    endpoint: ControlEndpoint,
    host: String,
    epoch: String,
    supports_directory: bool,
}

enum FolderQuery {
    Browse { reselect: Option<String> },
    Complete,
    Validate,
}

pub(in crate::workspace) struct Draft {
    destination: Destination,
    return_to_picker: bool,
    folder: Text,
    name: Text,
    field: Field,
    default_name: String,
    name_edited: bool,
    hidden: bool,
    prepared: Option<Prepared>,
    browser: Option<Task<()>>,
    queries: Option<watch::Sender<(u64, BrowseDirectories)>>,
    revision: u64,
    pending: Option<FolderQuery>,
    listing: Option<DirectoryListing>,
    choice: usize,
    scroll: ScrollHandle,
    reveal_folder: bool,
    status: Option<String>,
    connecting: bool,
    creating: Option<Option<String>>,
    folder_input: Option<Entity<TextInput>>,
    name_input: Option<Entity<TextInput>>,
    _subs: Vec<Subscription>,
}

impl Draft {
    fn new(destination: Destination, return_to_picker: bool, default_name: String) -> Self {
        let mut name = Text::default();
        name.set(default_name.clone());
        Self {
            destination: destination.with_daemon_mode(true),
            return_to_picker,
            folder: Text::default(),
            name,
            field: Field::Folders,
            default_name,
            name_edited: false,
            hidden: false,
            prepared: None,
            browser: None,
            queries: None,
            revision: 0,
            pending: None,
            listing: None,
            choice: 0,
            scroll: ScrollHandle::new(),
            reveal_folder: false,
            status: None,
            connecting: false,
            creating: None,
            folder_input: None,
            name_input: None,
            _subs: Vec::new(),
        }
    }

    fn attach_inputs(&mut self, window: &mut Window, cx: &mut Context<WorkspaceView>) {
        let folder_input = cx.new(|cx| {
            let mut input = TextInput::new(
                TextInputOptions {
                    placeholder: "Default workspace folder".into(),
                    max_bytes: MAX_PATH,
                    filter: InputFilter::NoControl,
                    height: Some(ui_px(32.)),
                    ..Default::default()
                },
                window,
                cx,
            );
            input.set_text(self.folder.value.clone(), cx);
            input
        });
        let name_input = cx.new(|cx| {
            let mut input = TextInput::new(
                TextInputOptions {
                    placeholder: "Workspace name".into(),
                    max_bytes: 1024,
                    filter: InputFilter::NoControl,
                    height: Some(ui_px(32.)),
                    ..Default::default()
                },
                window,
                cx,
            );
            input.set_text(self.name.value.clone(), cx);
            input
        });
        let sub_folder =
            cx.subscribe_in(&folder_input, window, |view, input, event, window, cx| {
                let Some(draft) = &mut view.creation else {
                    return;
                };
                match event {
                    TextInputEvent::Changed { composing } => {
                        let value = input.read(cx).text().to_owned();
                        draft.folder.value = value;
                        draft.folder.composing = *composing;
                        draft.field = Field::Folder;
                        draft.edited();
                        cx.notify();
                    }
                    TextInputEvent::Submit => view.submit_workspace(window, cx),
                    TextInputEvent::Focus => {
                        if draft.creating.is_none() && !draft.is_composing(cx) {
                            draft.field = Field::Folder;
                            cx.notify();
                        }
                    }
                    TextInputEvent::Cleared => {}
                }
            });
        let sub_name = cx.subscribe_in(&name_input, window, |view, input, event, window, cx| {
            let Some(draft) = &mut view.creation else {
                return;
            };
            match event {
                TextInputEvent::Changed { composing } => {
                    let value = input.read(cx).text().to_owned();
                    draft.name.value = value;
                    draft.name.composing = *composing;
                    draft.field = Field::Name;
                    draft.edited();
                    cx.notify();
                }
                TextInputEvent::Submit => view.submit_workspace(window, cx),
                TextInputEvent::Focus => {
                    if draft.creating.is_none() && !draft.is_composing(cx) {
                        draft.field = Field::Name;
                        cx.notify();
                    }
                }
                TextInputEvent::Cleared => {}
            }
        });
        self.folder_input = Some(folder_input);
        self.name_input = Some(name_input);
        self._subs = vec![sub_folder, sub_name];
    }

    fn sync_inputs(&self, cx: &mut App) {
        if let Some(folder_input) = &self.folder_input {
            let next = self.folder.value.clone();
            folder_input.update(cx, |input, cx| {
                if input.text() != next {
                    input.set_text(next, cx);
                }
            });
        }
        if let Some(name_input) = &self.name_input {
            let next = self.name.value.clone();
            name_input.update(cx, |input, cx| {
                if input.text() != next {
                    input.set_text(next, cx);
                }
            });
        }
    }

    fn set_inputs_read_only(&self, read_only: bool, cx: &mut App) {
        if let Some(folder_input) = &self.folder_input {
            folder_input.update(cx, |input, cx| input.set_read_only(read_only, cx));
        }
        if let Some(name_input) = &self.name_input {
            name_input.update(cx, |input, cx| input.set_read_only(read_only, cx));
        }
    }

    fn focus_active_field(&self, window: &mut Window, cx: &mut App, setup_focus: &FocusHandle) {
        match self.field {
            Field::Folder => {
                if let Some(input) = &self.folder_input {
                    let focus = input.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                }
            }
            Field::Name => {
                if let Some(input) = &self.name_input {
                    let focus = input.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                }
            }
            Field::Folders => window.focus(setup_focus, cx),
        }
    }

    pub(in crate::workspace) fn is_composing(&self, cx: &App) -> bool {
        self.folder_input
            .as_ref()
            .is_some_and(|i| i.read(cx).is_composing())
            || self
                .name_input
                .as_ref()
                .is_some_and(|i| i.read(cx).is_composing())
    }

    pub(in crate::workspace) fn text(&self) -> &Text {
        match self.field {
            Field::Folder | Field::Folders => &self.folder,
            Field::Name => &self.name,
        }
    }

    fn propose_name(&mut self, name: Option<String>) {
        if !self.name_edited {
            self.name
                .set(name.unwrap_or_else(|| self.default_name.clone()));
        }
    }

    fn query(&mut self, path: String, kind: FolderQuery) {
        let Some(queries) = &self.queries else {
            return;
        };
        self.revision += 1;
        queries.send_replace((
            self.revision,
            BrowseDirectories {
                path,
                complete: matches!(kind, FolderQuery::Complete),
                show_hidden: self.hidden,
                validate_only: matches!(kind, FolderQuery::Validate),
            },
        ));
        self.pending = Some(kind);
        self.status = None;
    }

    fn browse_folder(&mut self, path: String, reselect: Option<String>) -> bool {
        if self.creating.is_none() && self.pending.is_none() && !self.text().composing {
            self.field = Field::Folders;
            self.query(path, FolderQuery::Browse { reselect });
            true
        } else {
            false
        }
    }

    fn selected_folder(&self) -> Option<&DirectoryEntry> {
        self.listing.as_ref()?.entries.get(self.choice)
    }

    fn select_folder(&mut self, index: usize) {
        let count = self.listing.as_ref().map_or(0, |list| list.entries.len());
        self.choice = index.min(count.saturating_sub(1));
        if count != 0 {
            self.scroll.scroll_to_item(self.choice);
        }
    }

    fn refresh_folders(&mut self) {
        if let Some(list) = &self.listing
            && self.folder.value == list.directory
        {
            let reselect = self.selected_folder().map(|entry| entry.path.clone());
            self.browse_folder(list.directory.clone(), reselect);
        } else {
            self.query(self.folder.value.clone(), FolderQuery::Complete);
        }
    }

    fn edited(&mut self) {
        match self.field {
            Field::Folder => {
                self.revision += 1;
                self.pending = None;
                self.listing = None;
                self.status = None;
                if !self.folder.composing {
                    self.query(self.folder.value.clone(), FolderQuery::Complete);
                }
            }
            Field::Folders => {}
            Field::Name => self.name_edited = true,
        }
    }

    fn can_submit(&self) -> bool {
        self.prepared.is_some()
            && self.creating.is_none()
            && matches!(self.pending, None | Some(FolderQuery::Complete))
            && !self.folder.composing
            && !self.name.composing
    }

    fn folder_key(&mut self, key: &Keystroke) -> bool {
        if !self
            .prepared
            .as_ref()
            .is_some_and(|host| host.supports_directory)
            || key.modifiers.control
            || key.modifiers.alt
            || key.modifiers.platform
        {
            return false;
        }
        match (self.field, key.key.as_str(), key.modifiers.shift) {
            (Field::Folders, "tab", true) | (Field::Name, "tab", false) => {
                self.field = Field::Folder;
            }
            (Field::Folder, "tab", true) => self.field = Field::Name,
            (Field::Name, "tab", true) => self.field = Field::Folders,
            (Field::Folder | Field::Folders, "tab", false) => {
                if self.pending.is_none() {
                    if let Some(entry) = self.selected_folder() {
                        self.browse_folder(entry.path.clone(), None);
                    } else {
                        self.field = Field::Name;
                    }
                }
            }
            (Field::Folder, "up" | "down", false) => {
                self.field = Field::Folders;
                self.select_folder(self.choice);
            }
            (Field::Folders, "up", false) => self.select_folder(self.choice.saturating_sub(1)),
            (Field::Folders, "down", false) => self.select_folder(self.choice + 1),
            (Field::Folders, "right", false) => {
                if let Some(entry) = self.selected_folder() {
                    self.browse_folder(entry.path.clone(), None);
                }
            }
            (Field::Folders, "left", false) => {
                if let Some(list) = &self.listing
                    && let Some(parent) = &list.parent
                {
                    self.browse_folder(parent.clone(), Some(list.directory.clone()));
                }
            }
            _ => return false,
        }
        true
    }
}

impl WorkspaceView {
    pub(in crate::workspace) fn new_workspace(
        &mut self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ui = self.session.as_ref().map(Session::ui);
        if self.connecting(ui.as_ref()) {
            return;
        }
        let destination = destination.with_daemon_mode(true);
        let count = ui
            .filter(|_| self.destination.as_ref() == Some(&destination))
            .and_then(|ui| ui.inventory)
            .or_else(|| {
                self.windows
                    .tracked_host(&destination)
                    .and_then(|known| known.inventory)
            })
            .map_or(0, |inventory| inventory.workspaces.len());
        let return_to_picker = std::mem::take(&mut self.switcher_open);
        self.clear_overlays(cx);
        let mut draft = Draft::new(
            destination,
            return_to_picker,
            format!("Workspace {}", count + 1),
        );
        draft.attach_inputs(window, cx);
        self.creation = Some(draft);
        window.focus(&self.setup_focus, cx);
        self.prepare_folder_host(window, cx);
    }

    fn register_prepared_host(
        &mut self,
        destination: Destination,
        prepared: &Prepared,
        cx: &mut Context<Self>,
    ) {
        let Ok(host_id) = uuid::Uuid::parse_str(&prepared.host) else {
            return;
        };
        let epoch = uuid::Uuid::parse_str(&prepared.epoch).ok();
        let was_tracked_offline = self
            .windows
            .tracked_host(&destination)
            .is_some_and(|tracked| !tracked.live);
        self.lookup_errors.remove(&destination);
        self.host_lookups.remove(&destination);
        self.windows.register_discovered_host(
            destination.clone(),
            host_id,
            epoch,
            prepared.endpoint.clone(),
            None,
            cx,
        );
        if was_tracked_offline {
            self.windows.reconnect_tracked_host(&destination, cx);
        }
    }

    pub(in crate::workspace) fn cancel_creation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.creation.as_ref() else {
            return;
        };
        if draft.creating.is_some() {
            return;
        }
        let destination = draft.destination.clone();
        if draft.return_to_picker {
            self.creation = None;
            self.switcher_open = true;
            if self
                .windows
                .tracked_host(&destination)
                .is_none_or(|tracked| !tracked.live)
            {
                self.load_machine(destination, cx);
            }
            if !self.switcher.focus_input(window, cx) {
                window.focus(&self.setup_focus, cx);
            }
            cx.notify();
        } else {
            self.dismiss_overlay(window, cx);
        }
    }

    fn prepare_folder_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.creation.as_mut() else {
            return;
        };
        let destination = draft.destination.clone();
        let current = self
            .session
            .as_ref()
            .map(Session::ui)
            .filter(|ui| ui.connected && self.destination.as_ref() == Some(&destination));
        let known_endpoint = current.as_ref().and_then(|ui| ui.endpoint.clone());
        let expected_host = current.and_then(|ui| ui.host_id).or_else(|| {
            self.windows
                .tracked_host(&destination)
                .map(|known| known.host_id)
        });
        draft.prepared = None;
        draft.browser = None;
        draft.queries = None;
        draft.pending = None;
        draft.listing = None;
        draft.connecting = true;
        draft.status = Some(format!("Connecting to {}…", machine_label(&destination)));
        let result = browser::start(
            destination,
            known_endpoint,
            expected_host,
            self.store.clone(),
        );
        let (queries, mut updates, mut prompts) = match result {
            Ok(channels) => channels,
            Err(error) => {
                draft.connecting = false;
                draft.status = Some(crate::error_format::format_desktop_error(&error));
                cx.notify();
                return;
            }
        };
        draft.queries = Some(queries);
        draft.browser = Some(cx.spawn_in(window, async move |view, cx| {
            loop {
                corvid_async::select! {
                    update = updates.recv() => {
                        let Some(update) = update else { break };
                        if view.update_in(cx, |view, window, cx| {
                            let setup_focus = view.setup_focus.clone();
                            let newly_prepared = if let Some(draft) = &mut view.creation {
                                let was_prepared = draft.prepared.is_some();
                                let prev_field = draft.field;
                                let finished = draft.update(update);
                                let newly_prepared = (!was_prepared)
                                    .then(|| draft.prepared.clone())
                                    .flatten()
                                    .map(|prepared| (draft.destination.clone(), prepared));
                                if finished {
                                    view.finish_workspace(window, cx);
                                } else {
                                    draft.sync_inputs(cx);
                                    if draft.field != prev_field {
                                        draft.focus_active_field(window, cx, &setup_focus);
                                    }
                                }
                                cx.notify();
                                newly_prepared
                            } else {
                                None
                            };
                            if let Some((destination, prepared)) = newly_prepared {
                                view.register_prepared_host(destination, &prepared, cx);
                            }
                        }).is_err() {
                            break;
                        }
                    }
                    Some(prompt) = prompts.recv() => {
                        let answer = view.update_in(cx, |_, window, cx| prompt.show(window, cx));
                        if let Ok(answer) = answer {
                            answer.await;
                        }
                    }
                }
            }
        }));
        cx.notify();
    }

    pub(in crate::workspace) fn creation_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let no_cmd_mods = !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform;
        let setup_focus = self.setup_focus.clone();
        let Some(draft) = self.creation.as_ref() else {
            return;
        };
        let composing = draft.is_composing(cx);
        if draft.creating.is_some() {
            cx.stop_propagation();
            return;
        }
        if composing || draft.text().composing {
            return;
        }
        match key.key.as_str() {
            "enter" if no_cmd_mods && !event.is_held => self.submit_workspace(window, cx),
            "enter" if no_cmd_mods => {}
            "escape" if no_cmd_mods => self.cancel_creation(window, cx),
            _ => {
                let Some(draft) = self.creation.as_mut() else {
                    return;
                };
                if !draft.folder_key(key) {
                    return;
                }
                draft.sync_inputs(cx);
                draft.focus_active_field(window, cx, &setup_focus);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn submit_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ui = self.session.as_ref().map(Session::ui);
        if self.connecting(ui.as_ref()) {
            return;
        }
        let Some(draft) = self.creation.as_mut() else {
            return;
        };
        if !draft.can_submit() {
            return;
        }
        if !draft.folder.value.is_empty() {
            draft.query(draft.folder.value.clone(), FolderQuery::Validate);
            draft.status = Some("Checking the workspace folder…".into());
            cx.notify();
            return;
        }
        draft.propose_name(None);
        self.finish_workspace(window, cx);
    }

    fn finish_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ui = self.session.as_ref().map(Session::ui);
        let busy = self.connecting(ui.as_ref());
        let Some(draft) = self.creation.as_mut() else {
            return;
        };
        let Some(prepared) = &draft.prepared else {
            return;
        };
        let label = corvid_core::layout::clean_title(&draft.name.value);
        if label.is_empty() {
            draft.status = Some("Enter a workspace name.".into());
            cx.notify();
            return;
        }
        let directory = (!draft.folder.value.is_empty()).then(|| draft.folder.value.clone());
        if directory.is_some() && !prepared.supports_directory {
            return;
        }
        if busy {
            draft.status = Some("Wait for the current connection to finish and try again.".into());
            cx.notify();
            return;
        }
        let old = self
            .selected
            .as_ref()
            .filter(|_| self.destination.as_ref() == Some(&draft.destination))
            .map(|view| view.workspace_id.clone());
        draft.creating = Some(old);
        draft.set_inputs_read_only(true, cx);
        draft.status = Some("Creating workspace…".into());
        if self.destination.as_ref() == Some(&draft.destination)
            && ui.is_some_and(|ui| {
                ui.connected && !ui.changing && ui.host_id.as_ref() == Some(&prepared.host)
            })
            && let Some(session) = &self.session
        {
            session.create(match directory {
                Some(directory) => Target::Workspace(WorkspaceCreation { label, directory }),
                None => Target::WorkspaceLabel(label),
            });
        } else {
            let destination = draft.destination.clone();
            let target = AttachTarget::NewWorkspace {
                label,
                directory,
                endpoint: prepared.endpoint.clone(),
                host_id: prepared.host.clone(),
            };
            self.switch_to(destination, target, window, cx);
        }
        cx.notify();
    }

    pub(in crate::workspace) fn creation_failed(&mut self, error: String, cx: &mut Context<Self>) {
        if let Some(draft) = &mut self.creation
            && draft.creating.take().is_some()
        {
            draft.set_inputs_read_only(false, cx);
            draft.status = Some(error);
        }
    }

    pub(in crate::workspace) fn sync_creation(
        &mut self,
        ui: &Ui,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = &mut self.creation else {
            return;
        };
        let Some(old) = &draft.creating else { return };
        if ui.changing || self.host_switch.is_some() {
            return;
        }
        if let Some(selected) = ui.selected.as_ref().filter(|_| ui.connected)
            && ui.host_id.as_ref() == draft.prepared.as_ref().map(|prepared| &prepared.host)
            && self.destination.as_ref() == Some(&draft.destination)
            && Some(&selected.workspace_id) != old.as_ref()
        {
            if let Some(host) = &ui.host_id
                && !draft.folder.value.is_empty()
            {
                let paths = self.recent_folders.entry(host.clone()).or_default();
                paths.retain(|path| path != &draft.folder.value);
                paths.insert(0, draft.folder.value.clone());
                paths.truncate(RECENT_LIMIT);
            }
            self.dismiss_overlay(window, cx);
        } else {
            self.creation_failed(ui.message.clone(), cx);
        }
    }

    pub(in crate::workspace) fn creation_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(draft) = self.creation.as_mut() else {
            return div();
        };
        if std::mem::take(&mut draft.reveal_folder) {
            let revision = draft.revision;
            let choice = draft.choice;
            let view = cx.entity().downgrade();
            // GPUI uses the scroll viewport bounds from the previous layout pass.
            window.on_next_frame(move |_, cx| {
                let _ = view.update(cx, |view, cx| {
                    if let Some(draft) = &view.creation
                        && draft.revision == revision
                        && draft.choice == choice
                    {
                        if choice == 0 {
                            draft.scroll.scroll_to_top_of_item(0);
                        } else {
                            draft.scroll.scroll_to_item(choice);
                        }
                        cx.notify();
                    }
                });
            });
        }
        let Some(draft) = self.creation.as_ref() else {
            return div();
        };
        let offset = 54.;
        let status = draft.status.as_deref().or(match draft.pending {
            Some(FolderQuery::Browse { .. } | FolderQuery::Complete) => Some("Loading folders…"),
            _ => None,
        });
        let theme = cx.global::<Appearance>().palette();
        let panel = div()
            .id("new-workspace")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(ui_px(560.))
            .max_w_full()
            .max_h(window.viewport_size().height - ui_px(offset).to_pixels(window.rem_size()))
            .gap(ui_px(8.))
            .p(ui_px(14.))
            .rounded_md()
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .text_color(rgb(theme.text))
            .child(
                div()
                    .flex_none()
                    .text_size(ui_px(18.))
                    .truncate()
                    .child(format!("New workspace on {}", machine_label(&draft.destination))),
            )
            .when_some(draft.prepared.as_ref(), |panel, prepared| {
                if prepared.supports_directory {
                    panel.child(self.creation_folders(draft, prepared, cx))
                } else {
                    panel.child(
                        div().text_color(rgb(theme.muted)).child(
                            "Update Corvid on this machine to choose a folder. The default starting folder is available.",
                        ),
                    )
                }
                .child(self.creation_field(Field::Name, "Workspace name", &draft.name, cx))
            })
            .when_some(status, |panel, status| {
                panel.child(
                    div()
                        .flex_none()
                        .text_size(ui_px(12.))
                        .text_color(rgb(theme.muted))
                        .child(status.to_owned()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_between()
                    .child({
                        let theme = cx.global::<crate::config::appearance::Appearance>().palette();
                        button("cancel-workspace", "Cancel", false, theme).on_click(cx.listener(
                            |view, _, window, cx| view.cancel_creation(window, cx),
                        ))
                    })
                    .child({
                        let theme = cx.global::<crate::config::appearance::Appearance>().palette();
                        if draft.can_submit() {
                            button("create-workspace", "Create", true, theme).on_click(
                                cx.listener(|view, _, window, cx| view.submit_workspace(window, cx)),
                            )
                        } else if draft.prepared.is_none() && !draft.connecting {
                            button("retry-workspace-host", "Retry", true, theme).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.prepare_folder_host(window, cx)
                                }),
                            )
                        } else {
                            button("create-workspace-disabled", "Create", false, theme)
                                .opacity(0.5)
                        }
                    }),
            );
        self.overlay(panel, false, cx)
    }

    fn creation_folders(&self, draft: &Draft, prepared: &Prepared, cx: &mut Context<Self>) -> Div {
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        let parent = draft
            .listing
            .as_ref()
            .and_then(|list| Some((list.parent.clone()?, list.directory.clone())));
        div()
            .flex()
            .flex_col()
            .flex_shrink(1.)
            .min_h_0()
            .gap(ui_px(4.))
            .child(self.creation_field(Field::Folder, "Folder path", &draft.folder, cx))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .gap(ui_px(4.))
                    .child(folder_button(
                        "workspace-home",
                        "Home",
                        "~".into(),
                        false,
                        theme,
                        cx,
                    ))
                    .when_some(parent, |row, (parent, child)| {
                        row.child(button("workspace-parent", "Up", false, theme).on_click(
                            cx.listener(move |view, _, window, cx| {
                                if view
                                    .creation
                                    .as_ref()
                                    .is_some_and(|draft| draft.is_composing(cx))
                                {
                                    return;
                                }
                                let Some(draft) = view.creation.as_mut() else {
                                    return;
                                };
                                if draft.browse_folder(parent.clone(), Some(child.clone())) {
                                    window.focus(&view.setup_focus, cx);
                                    cx.notify();
                                }
                            }),
                        ))
                    })
                    .child(
                        button(
                            "workspace-hidden",
                            if draft.hidden {
                                "Hide hidden"
                            } else {
                                "Show hidden"
                            },
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view
                                .creation
                                .as_ref()
                                .is_some_and(|draft| draft.is_composing(cx))
                            {
                                return;
                            }
                            let Some(draft) = view.creation.as_mut() else {
                                return;
                            };
                            if draft.pending.is_none()
                                && draft.creating.is_none()
                                && !draft.text().composing
                            {
                                draft.hidden = !draft.hidden;
                                draft.refresh_folders();
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        button("workspace-default", "Use default", false, theme).on_click(
                            cx.listener(|view, _, window, cx| {
                                let setup_focus = view.setup_focus.clone();
                                let Some(draft) = view.creation.as_mut() else {
                                    return;
                                };
                                if draft.creating.is_none() {
                                    draft.field = Field::Name;
                                    draft.folder.set(String::new());
                                    draft.revision += 1;
                                    draft.pending = None;
                                    draft.listing = None;
                                    draft.status = None;
                                    draft.propose_name(None);
                                    draft.sync_inputs(cx);
                                    draft.focus_active_field(window, cx, &setup_focus);
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .when_some(draft.listing.as_ref(), |panel, list| {
                panel
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_px(12.))
                            .text_color(rgb(theme.muted))
                            .child("↑↓ Move   ←→ Browse   Tab Complete   Shift+Tab Edit path"),
                    )
                    .child(
                        div()
                            .id("workspace-folders")
                            .flex()
                            .flex_col()
                            .flex_shrink(1.)
                            .min_h_0()
                            .max_h(ui_px(320.))
                            .overflow_y_scroll()
                            .track_scroll(&draft.scroll)
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(if draft.field == Field::Folders {
                                theme.text
                            } else {
                                theme.border
                            }))
                            .children(list.entries.iter().enumerate().map(|(index, entry)| {
                                folder_button(
                                    format!("workspace-folder-{index}"),
                                    entry.name.clone(),
                                    entry.path.clone(),
                                    index == draft.choice,
                                    theme,
                                    cx,
                                )
                            }))
                            .when(list.entries.is_empty(), |list| {
                                list.child(
                                    div()
                                        .px(ui_px(10.))
                                        .py(ui_px(5.))
                                        .text_color(rgb(theme.muted))
                                        .child("No matching folders"),
                                )
                            }),
                    )
                    .when(list.truncated, |panel| {
                        panel.child(
                            div()
                                .flex_none()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.muted))
                                .child("Type more of the folder name to narrow the results."),
                        )
                    })
            })
            .when_some(self.recent_folders.get(&prepared.host), |panel, paths| {
                panel.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(ui_px(4.))
                        .overflow_hidden()
                        .child(div().text_color(rgb(theme.muted)).child("Recent"))
                        .children(paths.iter().enumerate().take(3).map(|(index, path)| {
                            folder_button(
                                format!("workspace-recent-{index}"),
                                path.clone(),
                                path.clone(),
                                false,
                                theme,
                                cx,
                            )
                            .flex_1()
                            .min_w_0()
                        })),
                )
            })
    }

    fn creation_field(
        &self,
        field: Field,
        label: &'static str,
        _text: &Text,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let Some(draft) = self.creation.as_ref() else {
            return div();
        };
        let input = match field {
            Field::Folder | Field::Folders => draft.folder_input.as_ref(),
            Field::Name => draft.name_input.as_ref(),
        };
        div()
            .flex()
            .flex_col()
            .gap(ui_px(3.))
            .flex_none()
            .min_w_0()
            .child(
                div()
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child(label),
            )
            .when_some(input.cloned(), |col, input| col.child(input))
    }
}

fn folder_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    path: String,
    active: bool,
    theme: crate::config::appearance::ThemePalette,
    cx: &mut Context<WorkspaceView>,
) -> Stateful<Div> {
    button(id, label, active, theme)
        .truncate()
        .on_click(cx.listener(move |view, _, window, cx| {
            if view
                .creation
                .as_ref()
                .is_some_and(|draft| draft.is_composing(cx))
            {
                return;
            }
            let Some(draft) = view.creation.as_mut() else {
                return;
            };
            if draft.browse_folder(path.clone(), None) {
                window.focus(&view.setup_focus, cx);
                cx.notify();
            }
        }))
}

#[cfg(test)]
mod tests {
    use super::browser::Update;
    use super::*;

    fn connected_browser() -> (Draft, watch::Receiver<(u64, BrowseDirectories)>) {
        let (queries, pending) = watch::channel((0, BrowseDirectories::default()));
        let alias = SshAlias::new("test-machine".into()).unwrap();
        let mut draft = Draft::new(Destination::Ssh(alias.clone()), true, "Workspace 1".into());
        draft.queries = Some(queries);
        assert!(!draft.update(Update::Ready(Prepared {
            endpoint: ControlEndpoint::Ssh(alias),
            host: "test-host".into(),
            epoch: "test-epoch".into(),
            supports_directory: true,
        })));
        (draft, pending)
    }

    fn listing(directory: &str, parent: Option<&str>, names: &[&str]) -> DirectoryListing {
        DirectoryListing {
            directory: directory.into(),
            parent: parent.map(str::to_owned),
            folder_name: directory
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            entries: names
                .iter()
                .map(|name| DirectoryEntry {
                    name: (*name).into(),
                    path: format!("{}/{name}", directory.trim_end_matches('/')),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn press(draft: &mut Draft, key: &'static str) {
        assert!(draft.folder_key(&Keystroke::parse(key).unwrap()));
    }

    #[test]
    fn opens_home_then_reselects_the_folder_after_going_up() {
        let (mut draft, queries) = connected_browser();
        assert_eq!(queries.borrow().1.path, "~");
        let names: Vec<_> = (1..=32).map(|i| format!("folder-{i:02}")).collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let home = listing("/home", Some("/"), &names);
        draft.update(Update::Listed(draft.revision, Ok(home.clone())));
        assert_eq!(draft.folder.value, "/home");
        for _ in 0..40 {
            press(&mut draft, "down");
        }
        assert_eq!(draft.choice, 31);
        press(&mut draft, "right");
        assert_eq!(queries.borrow().1.path, "/home/folder-32");
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home/folder-32", Some("/home"), &[])),
        ));
        assert_eq!(draft.folder.value, "/home/folder-32");
        assert_eq!(draft.name.value, "folder-32");
        press(&mut draft, "left");
        assert_eq!(queries.borrow().1.path, "/home");
        draft.update(Update::Listed(draft.revision, Ok(home)));
        assert_eq!(draft.selected_folder().unwrap().name, "folder-32");
    }

    #[test]
    fn tab_completes_a_path_and_ignores_older_replies() {
        let (mut draft, queries) = connected_browser();
        let old_revision = draft.revision;
        draft.update(Update::Listed(
            old_revision,
            Ok(listing("/home", Some("/"), &[])),
        ));
        press(&mut draft, "shift-tab");
        assert!(draft.field == Field::Folder);
        assert!(!draft.folder_key(&Keystroke::parse("left").unwrap()));
        draft.folder.set("/p".into());
        draft.edited();
        assert!(queries.borrow().1.complete);
        assert_eq!(queries.borrow().1.path, "/p");
        draft.update(Update::Listed(
            old_revision,
            Ok(listing("/home", Some("/"), &[])),
        ));
        assert!(draft.listing.is_none());
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/", None, &["projects"])),
        ));
        assert_eq!(draft.folder.value, "/p");
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/projects");
        assert!(!queries.borrow().1.complete);
        draft.name.set("My workspace".into());
        draft.name_edited = true;
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/projects", Some("/"), &[])),
        ));
        assert_eq!(draft.folder.value, "/projects");
        assert_eq!(draft.name.value, "My workspace");
    }

    #[test]
    fn an_inaccessible_child_keeps_the_current_folder_and_root_has_no_parent() {
        let (mut draft, _) = connected_browser();
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/", None, &["private"])),
        ));
        let at_root = draft.revision;
        press(&mut draft, "left");
        assert_eq!(draft.revision, at_root);
        press(&mut draft, "right");
        assert!(!draft.can_submit());
        draft.update(Update::Listed(
            draft.revision,
            Err(anyhow::anyhow!("Access denied")),
        ));
        assert_eq!(draft.folder.value, "/");
        assert_eq!(draft.selected_folder().unwrap().name, "private");
        assert_eq!(draft.status.as_deref(), Some("Access denied"));
        assert!(draft.can_submit());
    }

    #[test]
    fn workspace_draft_always_uses_daemon_destination_and_waits_for_host() {
        let draft = Draft::new(Destination::DirectLocal, false, "Workspace 1".into());
        assert_eq!(draft.destination, Destination::Local);
        assert!(!draft.can_submit());

        let alias = SshAlias::new("work".into()).unwrap();
        let ssh_draft = Draft::new(
            Destination::DirectSsh(alias.clone()),
            false,
            "Workspace 2".into(),
        );
        assert_eq!(ssh_draft.destination, Destination::Ssh(alias));
        assert!(!ssh_draft.can_submit());

        #[cfg(windows)]
        {
            let distro = corvid_client::WslDistribution::new("Ubuntu".into()).unwrap();
            let wsl_draft = Draft::new(
                Destination::DirectWsl(distro.clone()),
                false,
                "Workspace 3".into(),
            );
            assert_eq!(wsl_draft.destination, Destination::Wsl(distro));
            assert!(!wsl_draft.can_submit());
        }
    }
}
