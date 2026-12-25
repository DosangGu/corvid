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
mod paths;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Folder,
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
    queries: Option<watch::Sender<(u64, BrowseDirectories, bool)>>,
    revision: u64,
    pending: Option<FolderQuery>,
    listing: Option<DirectoryListing>,
    full_cache: Option<DirectoryListing>,
    choice: Option<usize>,
    selection_explicit: bool,
    pending_tab_complete: bool,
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
            field: Field::Folder,
            default_name,
            name_edited: false,
            hidden: false,
            prepared: None,
            browser: None,
            queries: None,
            revision: 0,
            pending: None,
            listing: None,
            full_cache: None,
            choice: None,
            selection_explicit: false,
            pending_tab_complete: false,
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
                    placeholder: "Folder path (type to filter, Tab to complete)".into(),
                    max_bytes: MAX_PATH,
                    filter: InputFilter::NoControl,
                    bubble_right_at_end: true,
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
                    TextInputEvent::Submit => view.handle_folder_enter(window, cx),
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

    fn focus_active_field(&self, window: &mut Window, cx: &mut App) {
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
            Field::Folder => &self.folder,
            Field::Name => &self.name,
        }
    }

    fn propose_name(&mut self, name: Option<String>) {
        if !self.name_edited {
            self.name
                .set(name.unwrap_or_else(|| self.default_name.clone()));
        }
    }

    fn query(&mut self, path: String, kind: FolderQuery, immediate: bool) {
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
            immediate,
        ));
        self.pending = Some(kind);
        self.status = None;
    }

    fn browse_folder(&mut self, path: String, reselect: Option<String>) -> bool {
        if self.creating.is_none()
            && !matches!(self.pending, Some(FolderQuery::Validate))
            && !self.text().composing
        {
            self.field = Field::Folder;
            self.pending_tab_complete = false;
            self.query(path, FolderQuery::Browse { reselect }, true);
            true
        } else {
            false
        }
    }

    fn selected_folder(&self) -> Option<&DirectoryEntry> {
        self.listing.as_ref()?.entries.get(self.choice?)
    }

    fn select_folder(&mut self, index: usize) {
        let count = self.listing.as_ref().map_or(0, |list| list.entries.len());
        if count == 0 {
            self.choice = None;
            self.selection_explicit = false;
            return;
        }
        let clamped = index.min(count - 1);
        self.choice = Some(clamped);
        self.selection_explicit = true;
        self.scroll.scroll_to_item(clamped);
    }

    fn refresh_folders(&mut self) {
        self.pending_tab_complete = false;
        let filter = paths::split_dir_and_filter(&self.folder.value).1;
        if filter.is_empty()
            && let Some(list) = &self.listing
        {
            let reselect = self.selected_folder().map(|entry| entry.path.clone());
            self.browse_folder(list.directory.clone(), reselect);
        } else {
            self.query(self.folder.value.clone(), FolderQuery::Complete, true);
        }
    }

    fn toggle_hidden(&mut self) {
        if self.creating.is_some()
            || matches!(self.pending, Some(FolderQuery::Validate))
            || self.text().composing
        {
            return;
        }
        self.hidden = !self.hidden;
        self.full_cache = None;
        self.refresh_folders();
    }

    fn complete_with_tab(&mut self) {
        if matches!(self.pending, Some(FolderQuery::Complete)) {
            self.pending_tab_complete = true;
            self.query(self.folder.value.clone(), FolderQuery::Complete, true);
            return;
        }
        if matches!(
            self.pending,
            Some(FolderQuery::Browse { .. } | FolderQuery::Validate)
        ) {
            return;
        }
        let Some(list) = &self.listing else {
            return;
        };
        if list.entries.is_empty() {
            return;
        }
        let (dir, filter) = paths::split_dir_and_filter(&self.folder.value);
        if !filter.is_empty()
            && !self.selection_explicit
            && let Some(lcp) = paths::longest_common_prefix(&list.entries, filter)
        {
            let sep = paths::host_separator(Some(list), &self.folder.value);
            let mut next = if dir.is_empty() {
                String::new()
            } else {
                paths::with_trailing_separator(dir, sep)
            };
            next.push_str(&lcp);
            self.folder.set(next);
            self.field = Field::Folder;
            self.edited();
            return;
        }
        if let Some(target) = self
            .selected_folder()
            .or_else(|| list.entries.first())
            .cloned()
        {
            self.browse_folder(target.path, None);
        }
    }

    fn pop_segment(&mut self) {
        if self.creating.is_some()
            || matches!(self.pending, Some(FolderQuery::Validate))
            || self.text().composing
        {
            return;
        }
        let sep = paths::host_separator(self.listing.as_ref(), &self.folder.value);
        let next = paths::pop_path_segment(&self.folder.value, sep);
        if next == self.folder.value {
            return;
        }
        self.folder.set(next.clone());
        let (input_dir, filter) = paths::split_dir_and_filter(&next);
        let matches_cache = self.full_cache.as_ref().is_some_and(|cache| {
            paths::matches_listing_directory(&cache.directory, input_dir, &cache.home)
        });
        if !matches_cache && filter.is_empty() && !next.is_empty() {
            self.browse_folder(next, None);
        } else {
            self.edited();
        }
    }

    fn edited(&mut self) {
        match self.field {
            Field::Folder => {
                self.selection_explicit = false;
                self.pending_tab_complete = false;
                self.status = None;
                if self.folder.composing {
                    return;
                }
                let (input_dir, filter) = paths::split_dir_and_filter(&self.folder.value);
                if let Some(cache) = self.full_cache.clone()
                    && paths::matches_listing_directory(&cache.directory, input_dir, &cache.home)
                    && (self.hidden || !filter.starts_with('.'))
                {
                    let filtered = paths::client_filter_entries(&cache.entries, filter);
                    let choice = if filter.is_empty() {
                        None
                    } else {
                        (!filtered.is_empty()).then_some(0)
                    };
                    if filter.is_empty() {
                        self.propose_name(cache.folder_name.clone());
                    }
                    self.revision += 1;
                    self.pending = None;
                    self.choice = choice;
                    self.reveal_folder = true;
                    self.listing = Some(DirectoryListing {
                        entries: filtered,
                        ..cache
                    });
                } else {
                    self.query(self.folder.value.clone(), FolderQuery::Complete, false);
                }
            }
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
        let supports_dir = self
            .prepared
            .as_ref()
            .is_some_and(|host| host.supports_directory);
        let mods = key.modifiers;
        let key_name = crate::config::shortcuts::key(key);
        let no_cmd = !mods.control && !mods.alt && !mods.platform;
        let only_alt = mods.alt && !mods.control && !mods.platform && !mods.shift;
        let only_ctrl = mods.control && !mods.alt && !mods.platform && !mods.shift;

        if !supports_dir {
            return false;
        }

        if no_cmd && key.key == "tab" {
            match (self.field, mods.shift) {
                (Field::Folder, true) => self.field = Field::Name,
                (Field::Name, _) => self.field = Field::Folder,
                (Field::Folder, false) => self.complete_with_tab(),
            }
            return true;
        }

        if self.field != Field::Folder {
            return false;
        }

        if no_cmd && !mods.shift {
            match key.key.as_str() {
                "down" => {
                    let next = match self.choice {
                        None => 0,
                        Some(idx) => idx + 1,
                    };
                    self.select_folder(next);
                    return true;
                }
                "up" => {
                    let filter = paths::split_dir_and_filter(&self.folder.value).1;
                    if self.choice == Some(0) && filter.is_empty() {
                        self.choice = None;
                        self.selection_explicit = false;
                    } else if let Some(idx) = self.choice {
                        self.select_folder(idx.saturating_sub(1));
                    }
                    return true;
                }
                "right" => {
                    if let Some(target) = self
                        .selected_folder()
                        .or_else(|| self.listing.as_ref()?.entries.first())
                        .cloned()
                    {
                        self.browse_folder(target.path, None);
                    }
                    return true;
                }
                _ => {}
            }
        }

        if only_alt {
            match key.key.as_str() {
                "right" => {
                    if let Some(target) = self
                        .selected_folder()
                        .or_else(|| self.listing.as_ref()?.entries.first())
                        .cloned()
                    {
                        self.browse_folder(target.path, None);
                    }
                    return true;
                }
                "left" | "up" => {
                    if let Some(list) = &self.listing
                        && let Some(parent) = &list.parent
                    {
                        self.browse_folder(parent.clone(), Some(list.directory.clone()));
                    }
                    return true;
                }
                "backspace" => {
                    self.pop_segment();
                    return true;
                }
                _ => {}
            }
        }

        if only_ctrl {
            if key_name.eq_ignore_ascii_case("w") {
                self.pop_segment();
                return true;
            }
            if key_name.eq_ignore_ascii_case("h") {
                self.toggle_hidden();
                return true;
            }
        }

        false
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
        draft.focus_active_field(window, cx);
        self.creation = Some(draft);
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
        draft.full_cache = None;
        draft.choice = None;
        draft.selection_explicit = false;
        draft.pending_tab_complete = false;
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
                                    if draft.field != prev_field
                                        || (!was_prepared && draft.prepared.is_some())
                                    {
                                        draft.focus_active_field(window, cx);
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
        let submit_mod = if cfg!(target_os = "macos") {
            key.modifiers.platform
                && !key.modifiers.control
                && !key.modifiers.alt
                && !key.modifiers.shift
        } else {
            key.modifiers.control
                && !key.modifiers.platform
                && !key.modifiers.alt
                && !key.modifiers.shift
        };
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
            "enter" if submit_mod && !event.is_held => self.submit_workspace(window, cx),
            "enter" if submit_mod => {}
            "enter" if no_cmd_mods && !event.is_held => {
                if draft.field == Field::Folder {
                    self.handle_folder_enter(window, cx);
                } else {
                    self.submit_workspace(window, cx);
                }
            }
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
                draft.focus_active_field(window, cx);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn handle_folder_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let action = {
            let Some(draft) = self.creation.as_mut() else {
                return;
            };
            if draft.creating.is_some()
                || draft.is_composing(cx)
                || draft.folder.composing
                || draft.name.composing
            {
                return;
            }
            if !draft
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.supports_directory)
            {
                true
            } else {
                let filter = paths::split_dir_and_filter(&draft.folder.value).1;
                let sep = paths::host_separator(draft.listing.as_ref(), &draft.folder.value);
                if filter.is_empty() {
                    if draft.selection_explicit
                        && let Some(entry) = draft.selected_folder().cloned()
                    {
                        draft.browse_folder(entry.path, None);
                        false
                    } else {
                        true
                    }
                } else if let Some(entry) = draft.selected_folder().cloned() {
                    if !draft.selection_explicit
                        && paths::exact_name_match(&entry.name, filter, sep)
                    {
                        true
                    } else {
                        draft.browse_folder(entry.path, None);
                        false
                    }
                } else {
                    true
                }
            }
        };
        if action {
            self.submit_workspace(window, cx);
        } else if let Some(draft) = self.creation.as_ref() {
            draft.sync_inputs(cx);
            draft.focus_active_field(window, cx);
            cx.notify();
        }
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
            draft.query(draft.folder.value.clone(), FolderQuery::Validate, true);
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
                        let target = choice.unwrap_or(0);
                        if target == 0 {
                            draft.scroll.scroll_to_top_of_item(0);
                        } else {
                            draft.scroll.scroll_to_item(target);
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
        let status = draft.status.as_deref();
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
        let filter = paths::split_dir_and_filter(&draft.folder.value)
            .1
            .to_owned();
        let is_loading = matches!(
            draft.pending,
            Some(FolderQuery::Browse { .. } | FolderQuery::Complete)
        );
        let hint = if cfg!(target_os = "macos") {
            "Type to filter · Tab Complete/Open · ↑↓ Select · Alt+← Up · Ctrl+W Delete segment · Enter Open/Create · Cmd+Enter Create · Shift+Tab Name"
        } else {
            "Type to filter · Tab Complete/Open · ↑↓ Select · Alt+← Up · Ctrl+W Delete segment · Enter Open/Create · Ctrl+Enter Create · Shift+Tab Name"
        };
        div()
            .flex()
            .flex_col()
            .flex_shrink(1.)
            .min_h_0()
            .gap(ui_px(6.))
            .child(self.creation_field(Field::Folder, "Folder path", &draft.folder, cx))
            .when_some(draft.listing.as_ref(), |panel, list| {
                let crumbs = paths::breadcrumbs(&list.directory, &list.home);
                let crumb_count = crumbs.len();
                panel.when(!crumbs.is_empty(), |panel| {
                    panel.child(
                        div()
                            .flex()
                            .flex_none()
                            .flex_wrap()
                            .items_center()
                            .gap(ui_px(2.))
                            .text_size(ui_px(12.))
                            .children(crumbs.into_iter().enumerate().map(|(index, crumb)| {
                                let is_last = index + 1 == crumb_count;
                                let mut row = div().flex().items_center().gap(ui_px(2.));
                                if index > 0 {
                                    row = row.child(div().text_color(rgb(theme.muted)).child("›"));
                                }
                                if crumb.clickable && !is_last {
                                    let target = crumb.path;
                                    row.child(
                                        div()
                                            .id(format!("workspace-crumb-{index}"))
                                            .px(ui_px(4.))
                                            .py(ui_px(1.))
                                            .rounded(gpui::px(4.))
                                            .text_color(rgb(theme.muted))
                                            .cursor_pointer()
                                            .hover(move |style| {
                                                style
                                                    .bg(rgb(theme.hover_surface))
                                                    .text_color(rgb(theme.text))
                                            })
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                browse_and_refocus(
                                                    view,
                                                    target.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(crumb.label),
                                    )
                                } else {
                                    row.child(
                                        div()
                                            .px(ui_px(4.))
                                            .py(ui_px(1.))
                                            .text_color(rgb(if is_last {
                                                theme.text
                                            } else {
                                                theme.muted
                                            }))
                                            .child(crumb.label),
                                    )
                                }
                            })),
                    )
                })
            })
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
                                browse_and_refocus(
                                    view,
                                    parent.clone(),
                                    Some(child.clone()),
                                    window,
                                    cx,
                                );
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
                        .on_click(cx.listener(|view, _, window, cx| {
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
                            draft.toggle_hidden();
                            draft.focus_active_field(window, cx);
                            cx.notify();
                        })),
                    )
                    .child(
                        button("workspace-default", "Use default", false, theme).on_click(
                            cx.listener(|view, _, window, cx| {
                                let Some(draft) = view.creation.as_mut() else {
                                    return;
                                };
                                if draft.creating.is_none() {
                                    draft.field = Field::Name;
                                    draft.folder.set(String::new());
                                    draft.revision += 1;
                                    draft.pending = None;
                                    draft.listing = None;
                                    draft.full_cache = None;
                                    draft.choice = None;
                                    draft.selection_explicit = false;
                                    draft.pending_tab_complete = false;
                                    draft.status = None;
                                    draft.propose_name(None);
                                    draft.sync_inputs(cx);
                                    draft.focus_active_field(window, cx);
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .when_some(draft.listing.as_ref(), |panel, list| {
                let count_label = if list.truncated {
                    format!("{}+", list.entries.len())
                } else {
                    list.entries.len().to_string()
                };
                let header_label = if filter.is_empty() {
                    format!("Subfolders ({count_label})")
                } else {
                    format!("Matches for \"{filter}\" ({count_label})")
                };
                panel
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_between()
                            .text_size(ui_px(12.))
                            .text_color(rgb(theme.muted))
                            .child(header_label)
                            .when(is_loading, |row| row.child("Loading…")),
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
                            .border_color(rgb(theme.border))
                            .children(list.entries.iter().enumerate().map(|(index, entry)| {
                                folder_row(
                                    index,
                                    &entry.name,
                                    entry.path.clone(),
                                    &filter,
                                    draft.choice == Some(index),
                                    theme,
                                    cx,
                                )
                            }))
                            .when(list.entries.is_empty(), |list| {
                                let empty_text = if filter.is_empty() {
                                    "No subfolders — press Enter to use this folder".to_owned()
                                } else {
                                    format!("No folders matching \"{filter}\"")
                                };
                                list.child(
                                    div()
                                        .px(ui_px(10.))
                                        .py(ui_px(6.))
                                        .text_size(ui_px(13.))
                                        .text_color(rgb(theme.muted))
                                        .child(empty_text),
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
                    .child(
                        div()
                            .flex_none()
                            .text_size(ui_px(11.))
                            .text_color(rgb(theme.muted))
                            .child(hint),
                    )
            })
            .when_some(self.recent_folders.get(&prepared.host), |panel, paths| {
                panel.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(ui_px(4.))
                        .overflow_hidden()
                        .child(
                            div()
                                .text_size(ui_px(12.))
                                .text_color(rgb(theme.muted))
                                .child("Recent"),
                        )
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
            Field::Folder => draft.folder_input.as_ref(),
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

fn browse_and_refocus(
    view: &mut WorkspaceView,
    path: String,
    reselect: Option<String>,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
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
    if draft.browse_folder(path, reselect) {
        draft.focus_active_field(window, cx);
        cx.notify();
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
            browse_and_refocus(view, path.clone(), None, window, cx);
        }))
}

fn folder_row(
    index: usize,
    name: &str,
    path: String,
    filter: &str,
    active: bool,
    theme: crate::config::appearance::ThemePalette,
    cx: &mut Context<WorkspaceView>,
) -> Stateful<Div> {
    let label_el = if let Some((start, end)) = paths::highlight_match_range(name, filter) {
        let prefix = name[..start].to_owned();
        let matched = name[start..end].to_owned();
        let suffix = name[end..].to_owned();
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .when(!prefix.is_empty(), |el| {
                el.child(
                    div()
                        .text_color(rgb(if active { theme.text } else { theme.muted }))
                        .child(prefix),
                )
            })
            .child(
                div()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(theme.text))
                    .child(matched),
            )
            .when(!suffix.is_empty(), |el| {
                el.child(
                    div()
                        .truncate()
                        .text_color(rgb(if active { theme.text } else { theme.muted }))
                        .child(suffix),
                )
            })
    } else {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(rgb(if active { theme.text } else { theme.muted }))
            .child(name.to_owned())
    };
    div()
        .id(format!("workspace-folder-{index}"))
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(ui_px(8.))
        .px(ui_px(10.))
        .py(ui_px(5.))
        .rounded_md()
        .bg(rgb(if active {
            theme.active_surface
        } else {
            theme.panel
        }))
        .text_size(ui_px(13.))
        .cursor_pointer()
        .hover(move |style| {
            style
                .bg(rgb(theme.hover_surface))
                .text_color(rgb(theme.text))
        })
        .on_click(cx.listener(move |view, _, window, cx| {
            browse_and_refocus(view, path.clone(), None, window, cx);
        }))
        .child(label_el)
        .child(
            div()
                .flex_none()
                .text_color(rgb(if active { theme.text } else { theme.muted }))
                .child("›"),
        )
}

#[cfg(test)]
mod tests {
    use super::browser::Update;
    use super::*;

    fn connected_browser() -> (Draft, watch::Receiver<(u64, BrowseDirectories, bool)>) {
        let (queries, pending) = watch::channel((0, BrowseDirectories::default(), false));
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
            home: "/home".into(),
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

    fn folder_enter_submits(draft: &mut Draft) -> bool {
        let filter = paths::split_dir_and_filter(&draft.folder.value).1;
        let sep = paths::host_separator(draft.listing.as_ref(), &draft.folder.value);
        if filter.is_empty() {
            if draft.selection_explicit
                && let Some(entry) = draft.selected_folder().cloned()
            {
                draft.browse_folder(entry.path, None);
                false
            } else {
                true
            }
        } else if let Some(entry) = draft.selected_folder().cloned() {
            if !draft.selection_explicit && paths::exact_name_match(&entry.name, filter, sep) {
                true
            } else {
                draft.browse_folder(entry.path, None);
                false
            }
        } else {
            true
        }
    }

    #[test]
    fn opens_home_with_trailing_separator_and_reselects_after_going_up() {
        let (mut draft, queries) = connected_browser();
        assert_eq!(draft.field, Field::Folder);
        assert_eq!(queries.borrow().1.path, "~");
        assert!(queries.borrow().2);
        let names: Vec<_> = (1..=32).map(|i| format!("folder-{i:02}")).collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let home = listing("/home", Some("/"), &names);
        draft.update(Update::Listed(draft.revision, Ok(home.clone())));
        assert_eq!(draft.folder.value, "/home/");
        assert_eq!(draft.field, Field::Folder);
        assert_eq!(draft.choice, None);
        assert!(!draft.selection_explicit);
        for _ in 0..40 {
            press(&mut draft, "down");
        }
        assert_eq!(draft.choice, Some(31));
        assert!(draft.selection_explicit);
        press(&mut draft, "right");
        assert_eq!(queries.borrow().1.path, "/home/folder-32");
        assert!(queries.borrow().2);
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home/folder-32", Some("/home"), &[])),
        ));
        assert_eq!(draft.folder.value, "/home/folder-32/");
        assert_eq!(draft.name.value, "folder-32");
        assert_eq!(draft.field, Field::Folder);
        press(&mut draft, "alt-left");
        assert_eq!(queries.borrow().1.path, "/home");
        draft.update(Update::Listed(draft.revision, Ok(home)));
        assert_eq!(draft.selected_folder().unwrap().name, "folder-32");
        assert!(draft.selection_explicit);
    }

    #[test]
    fn continuous_drill_down_uses_cache_and_keeps_focus_in_folder_input() {
        let (mut draft, queries) = connected_browser();
        let home = listing("/home", Some("/"), &["source", "documents"]);
        draft.update(Update::Listed(draft.revision, Ok(home)));
        let home_rev = draft.revision;

        // Instant client-side filter without sending a daemon RPC or blanking listing.
        draft.folder.set("/home/so".into());
        draft.edited();
        assert_eq!(queries.borrow().1.path, "~");
        assert_eq!(draft.listing.as_ref().unwrap().entries.len(), 1);
        assert_eq!(draft.selected_folder().unwrap().name, "source");
        assert!(draft.revision > home_rev);

        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/source");
        assert!(queries.borrow().2);
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home/source", Some("/home"), &["DosangGu"])),
        ));
        assert_eq!(draft.folder.value, "/home/source/");
        assert_eq!(draft.field, Field::Folder);

        draft.folder.set("/home/source/dos".into());
        draft.edited();
        assert_eq!(draft.selected_folder().unwrap().name, "DosangGu");
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/source/DosangGu");
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing(
                "/home/source/DosangGu",
                Some("/home/source"),
                &["corvid"],
            )),
        ));
        assert_eq!(draft.folder.value, "/home/source/DosangGu/");

        draft.folder.set("/home/source/DosangGu/cor".into());
        draft.edited();
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/source/DosangGu/corvid");
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing(
                "/home/source/DosangGu/corvid",
                Some("/home/source/DosangGu"),
                &[],
            )),
        ));
        assert_eq!(draft.folder.value, "/home/source/DosangGu/corvid/");
        assert!(folder_enter_submits(&mut draft));
    }

    #[test]
    fn hybrid_tab_completes_lcp_then_enters_and_respects_explicit_selection() {
        let (mut draft, queries) = connected_browser();
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing(
                "/home",
                Some("/"),
                &["corvid", "corvid-wt", "my-app", "other-app"],
            )),
        ));

        // Longer common prefix completes to LCP on first Tab, then enters on second Tab.
        draft.folder.set("/home/cor".into());
        draft.edited();
        press(&mut draft, "tab");
        assert_eq!(draft.folder.value, "/home/corvid");
        assert_eq!(queries.borrow().1.path, "~");
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/corvid");

        // Explicit arrow selection bypasses LCP and enters immediately.
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home", Some("/"), &["corvid", "corvid-wt"])),
        ));
        draft.folder.set("/home/cor".into());
        draft.edited();
        press(&mut draft, "down");
        assert_eq!(draft.selected_folder().unwrap().name, "corvid-wt");
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/corvid-wt");

        // Substring-only matches have no usable LCP, so Tab enters the top match directly.
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home", Some("/"), &["my-app", "other-app"])),
        ));
        draft.folder.set("/home/app".into());
        draft.edited();
        press(&mut draft, "tab");
        assert_eq!(queries.borrow().1.path, "/home/my-app");
    }

    #[test]
    fn enter_behavior_distinguishes_navigation_from_submission() {
        let (mut draft, queries) = connected_browser();
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home", Some("/"), &["projects", "notes"])),
        ));

        // Completed dir with no explicit selection submits immediately.
        assert!(folder_enter_submits(&mut draft));

        // Explicit arrow selection enters subfolder; Up from index 0 returns to submit state.
        press(&mut draft, "down");
        assert_eq!(draft.choice, Some(0));
        press(&mut draft, "up");
        assert_eq!(draft.choice, None);
        assert!(!draft.selection_explicit);
        press(&mut draft, "down");
        assert!(!folder_enter_submits(&mut draft));
        assert_eq!(queries.borrow().1.path, "/home/projects");

        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home", Some("/"), &["projects"])),
        ));
        // Partial filter opens highlighted match instead of submitting invalid path.
        draft.folder.set("/home/pro".into());
        draft.edited();
        assert!(!folder_enter_submits(&mut draft));
        assert_eq!(queries.borrow().1.path, "/home/projects");

        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home", Some("/"), &["projects"])),
        ));
        // Exact folder name match submits directly without requiring a trailing slash.
        draft.folder.set("/home/projects".into());
        draft.edited();
        assert!(folder_enter_submits(&mut draft));
    }

    #[test]
    fn tab_during_in_flight_complete_flushes_and_ignores_older_replies() {
        let (mut draft, queries) = connected_browser();
        let old_revision = draft.revision;
        draft.update(Update::Listed(
            old_revision,
            Ok(listing("/home", Some("/"), &[])),
        ));
        draft.folder.set("/p".into());
        draft.edited();
        assert!(queries.borrow().1.complete);
        assert!(!queries.borrow().2);
        assert_eq!(queries.borrow().1.path, "/p");

        // Pressing Tab while Complete is pending flushes immediately and queues completion.
        press(&mut draft, "tab");
        assert!(queries.borrow().2);
        assert!(draft.pending_tab_complete);

        draft.update(Update::Listed(
            old_revision,
            Ok(listing("/home", Some("/"), &[])),
        ));
        assert!(draft.pending_tab_complete);

        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/", None, &["projects"])),
        ));
        assert!(!draft.pending_tab_complete);
        assert_eq!(queries.borrow().1.path, "/projects");
        assert!(!queries.borrow().1.complete);
        draft.name.set("My workspace".into());
        draft.name_edited = true;
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/projects", Some("/"), &[])),
        ));
        assert_eq!(draft.folder.value, "/projects/");
        assert_eq!(draft.name.value, "My workspace");
    }

    #[test]
    fn ctrl_w_and_alt_backspace_pop_one_path_segment() {
        let (mut draft, queries) = connected_browser();
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home/dosang/source", Some("/home/dosang"), &[])),
        ));
        assert_eq!(draft.folder.value, "/home/dosang/source/");
        press(&mut draft, "ctrl-w");
        assert_eq!(draft.folder.value, "/home/dosang/");
        assert_eq!(queries.borrow().1.path, "/home/dosang/");
        assert!(queries.borrow().2);

        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/home/dosang", Some("/home"), &[])),
        ));
        press(&mut draft, "alt-backspace");
        assert_eq!(draft.folder.value, "/home/");
        assert_eq!(queries.borrow().1.path, "/home/");
    }

    #[test]
    fn inaccessible_child_preserves_listing_and_failed_complete_clears_stale_listing() {
        let (mut draft, _) = connected_browser();
        draft.update(Update::Listed(
            draft.revision,
            Ok(listing("/", None, &["private"])),
        ));
        let at_root = draft.revision;
        press(&mut draft, "alt-left");
        assert_eq!(draft.revision, at_root);
        press(&mut draft, "right");
        assert!(!draft.can_submit());
        draft.update(Update::Listed(
            draft.revision,
            Err(anyhow::anyhow!("Access denied")),
        ));
        assert_eq!(draft.folder.value, "/");
        assert_eq!(draft.listing.as_ref().unwrap().entries[0].name, "private");
        assert_eq!(draft.status.as_deref(), Some("Access denied"));
        assert!(draft.can_submit());

        draft.folder.set("/missing/sub".into());
        draft.edited();
        draft.update(Update::Listed(
            draft.revision,
            Err(anyhow::anyhow!("Not found")),
        ));
        assert!(draft.listing.is_none());
        assert_eq!(draft.choice, None);
        assert_eq!(draft.status.as_deref(), Some("Not found"));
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
