use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as blocking};
use std::time::{Duration, Instant};

use super::focus::FocusRequest;
use corvid_async::{mpsc, oneshot, watch};
use corvid_protocol::ansi_screen::{Decoder, Screen};
use corvid_protocol::wire::{CloseView, ReorderTab, ViewSelection, WheelEncoding};

use super::image_cache::TerminalImageCache;
use super::model::{Destination, Grid, HistoryReply, Inventory, Ui, WheelTarget, in_pane};

pub(super) const MAX_CACHED_PANE_SCREENS: usize = 32;

#[derive(Clone)]
pub(super) struct Snapshot {
    pub(super) ui: Arc<Ui>,
    pub(super) pane_screens: Arc<HashMap<String, Arc<Screen>>>,
    pub(super) pane_images:
        Arc<HashMap<String, Vec<corvid_protocol::wire::TerminalImagePlacement>>>,
    pub(super) pane_cell_sizes: Arc<HashMap<String, (u32, u32)>>,
    pub(super) pane_colors: Arc<HashMap<String, corvid_protocol::wire::TerminalColors>>,
    pub(super) pane_order: VecDeque<String>,
    pub(super) active_screen_ready: bool,
    pub(super) meta: corvid_protocol::TerminalFrameMeta,
    pub(super) view_epoch: u64,
    pub(super) resize_base_revision: u64,
    pub(super) revision: u64,
}

impl Snapshot {
    pub(super) fn matches_revision(&self, revision: u64) -> bool {
        (self.resize_base_revision..=self.revision).contains(&revision)
    }

    pub(super) fn active_screen(&self) -> Option<&Arc<Screen>> {
        if !self.active_screen_ready {
            return None;
        }
        let pane = &self.ui.selected.as_ref()?.pane_id;
        self.pane_screens.get(pane)
    }

    pub(super) fn wheel_target(&self, pane: &str) -> Option<WheelTarget> {
        let screen = self.active_screen()?;
        if !self.ui.can_write() || self.ui.changing || !in_pane(&self.ui, pane) {
            return None;
        }
        Some(if self.meta.wheel_encoding != WheelEncoding::Disabled {
            WheelTarget::Mouse(self.meta.wheel_encoding)
        } else {
            match self.meta.alternate_screen {
                Some(true) => WheelTarget::Cursor {
                    application: screen.application_cursor,
                },
                Some(false) => WheelTarget::Scrollback,
                None => WheelTarget::LegacyScrollback,
            }
        })
    }

    pub(super) fn mouse_tracking_mode(
        &self,
        pane: &str,
    ) -> Option<corvid_protocol::wire::MouseTrackingMode> {
        use corvid_protocol::wire::MouseTrackingMode;

        match self.wheel_target(pane)? {
            WheelTarget::Mouse(_) => match self.meta.mouse_tracking {
                Some(mode) if mode != MouseTrackingMode::Unspecified => Some(mode),
                _ => Some(MouseTrackingMode::Button),
            },
            _ => Some(MouseTrackingMode::None),
        }
    }
}

#[cfg(test)]
pub(super) fn cache_pane_screen(state: &mut Snapshot, pane_id: String, screen: Arc<Screen>) {
    cache_pane_screen_inner(state, None, pane_id, screen);
}

fn cache_pane_screen_with_images(
    state: &mut Snapshot,
    images: &std::sync::Mutex<TerminalImageCache>,
    pane_id: String,
    screen: Arc<Screen>,
) {
    cache_pane_screen_inner(state, Some(images), pane_id, screen);
}

fn cache_pane_screen_inner(
    state: &mut Snapshot,
    images: Option<&std::sync::Mutex<TerminalImageCache>>,
    pane_id: String,
    screen: Arc<Screen>,
) {
    let screens = Arc::make_mut(&mut state.pane_screens);
    screens.insert(pane_id.clone(), screen);
    state.pane_order.retain(|id| id != &pane_id);
    state.pane_order.push_back(pane_id);
    let active_pane = state
        .ui
        .selected
        .as_ref()
        .map(|selected| selected.pane_id.as_str());
    while state.pane_order.len() > MAX_CACHED_PANE_SCREENS {
        let Some(oldest) = state.pane_order.pop_front() else {
            break;
        };
        if active_pane == Some(oldest.as_str()) {
            state.pane_order.push_back(oldest);
            if state.pane_order.len() <= 1 {
                break;
            }
            continue;
        }
        screens.remove(&oldest);
        Arc::make_mut(&mut state.pane_images).remove(&oldest);
        Arc::make_mut(&mut state.pane_cell_sizes).remove(&oldest);
        Arc::make_mut(&mut state.pane_colors).remove(&oldest);
        if let Some(images) = images
            && let Ok(mut cache) = images.lock()
        {
            cache.remove_pane(&oldest);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Changed {
    Ui,
    Screen,
    View,
}

type StateEdit = Box<dyn FnOnce(&mut Snapshot) -> Changed + Send>;

pub(crate) struct ClipboardWrite {
    pub(super) view_epoch: u64,
    pub(super) text: String,
}

pub(crate) struct TerminalNotificationEvent {
    pub(super) view_epoch: u64,
    pub(super) notification: corvid_protocol::wire::TerminalNotification,
}

pub(super) const MAX_PENDING_DND_REQUESTS: usize = 64;
const MAX_PENDING_SELECT_ITEMS: usize = 16;
const PENDING_SELECT_TTL: Duration = Duration::from_secs(2);
const PENDING_PANE_SYNC_TTL: Duration = Duration::from_millis(500);

pub(super) struct PendingSelectInput {
    pub(super) target: ViewSelection,
    pub(super) created: Instant,
    pub(super) items: VecDeque<(Vec<u8>, bool)>,
    pub(super) total_bytes: usize,
}

impl PendingSelectInput {
    fn new(target: ViewSelection) -> Self {
        Self {
            target,
            created: Instant::now(),
            items: VecDeque::new(),
            total_bytes: 0,
        }
    }
}

pub(super) struct PendingPaneSync {
    pub(super) from_pane: String,
    pub(super) to_pane: String,
    pub(super) committed: Instant,
}

type StateEditMsg = (StateEdit, Option<ViewChange>, blocking::SyncSender<()>);

pub(super) struct Shared {
    pub(super) edits: mpsc::Sender<StateEditMsg>,
    pub(super) snapshots: watch::Receiver<Arc<Snapshot>>,
    pub(super) screen_changed: watch::Sender<()>,
    pub(super) view_changed: watch::Sender<()>,
    pub(super) preview_tab: watch::Sender<Option<String>>,
    pub(super) clipboard: watch::Sender<Option<ClipboardWrite>>,
    pub(super) notifications: watch::Sender<Option<TerminalNotificationEvent>>,
    pub(super) dnd_requests:
        std::sync::Mutex<VecDeque<(u64, corvid_protocol::wire::TerminalDndRequest)>>,
    pub(super) dnd_changed: watch::Sender<u64>,
    pub(super) ui_changed: watch::Sender<()>,
    pub(super) ssh_control_reconnect: watch::Sender<()>,
    pub(super) view_change: Arc<AtomicBool>,
    pub(super) pending_select_input: Arc<std::sync::Mutex<Option<PendingSelectInput>>>,
    pub(super) pending_pane_sync: Arc<std::sync::Mutex<Option<PendingPaneSync>>>,
    pub(super) preview_resize_requests: std::sync::Mutex<HashMap<String, (u64, Grid)>>,
    pub(super) images: Arc<std::sync::Mutex<TerminalImageCache>>,
}

#[cfg(test)]
pub(super) type FrameModes = corvid_protocol::TerminalFrameMeta;

impl Shared {
    pub(super) fn new(
        destination: &Destination,
        runtime: &corvid_async::task::SharedWorker,
    ) -> Self {
        let mut state = Snapshot {
            ui: Arc::new(Ui::initial(destination)),
            pane_screens: Arc::new(HashMap::new()),
            pane_images: Arc::new(HashMap::new()),
            pane_cell_sizes: Arc::new(HashMap::new()),
            pane_colors: Arc::new(HashMap::new()),
            pane_order: VecDeque::new(),
            active_screen_ready: false,
            meta: corvid_protocol::TerminalFrameMeta::default(),
            view_epoch: 0,
            resize_base_revision: 0,
            revision: 0,
        };
        let (snapshots, latest) = watch::channel(Arc::new(state.clone()));
        let (edits, mut incoming) = mpsc::channel::<StateEditMsg>(2);
        let (screen_changed, _) = watch::channel(());
        let (view_changed, _) = watch::channel(());
        let (ui_changed, _) = watch::channel(());
        let screen = screen_changed.clone();
        let view = view_changed.clone();
        let ui = ui_changed.clone();
        let pending_pane_sync = Arc::new(std::sync::Mutex::new(None));
        let pending_pane_sync_actor = Arc::clone(&pending_pane_sync);
        runtime.spawn(async move {
            while let Some((edit, release, committed)) = incoming.recv().await {
                let previous_selected = state.ui.selected.clone();
                let changed = edit(&mut state);
                let next = Arc::new(state.clone());
                let released_view_change = release.is_some();
                if released_view_change
                    && let (Some(prev), Some(next_sel)) = (&previous_selected, &next.ui.selected)
                    && prev.pane_id != next_sel.pane_id
                    && next.ui.can_write()
                    && !next.ui.changing
                    && let Ok(mut sync) = pending_pane_sync_actor.lock()
                {
                    *sync = Some(PendingPaneSync {
                        from_pane: prev.pane_id.clone(),
                        to_pane: next_sel.pane_id.clone(),
                        committed: Instant::now(),
                    });
                }
                snapshots.send_modify(move |stored| {
                    *stored = next;
                    if let Some(reservation) = release {
                        reservation.release_without_notify();
                    }
                });
                if matches!(changed, Changed::Screen | Changed::View) {
                    screen.send_replace(());
                }
                if released_view_change || matches!(changed, Changed::Ui | Changed::View) {
                    ui.send_replace(());
                }
                if matches!(changed, Changed::View) {
                    view.send_replace(());
                }
                let _ = committed.send(());
            }
        });
        Self {
            edits,
            snapshots: latest,
            screen_changed,
            view_changed,
            preview_tab: watch::channel(None).0,
            clipboard: watch::channel(None).0,
            notifications: watch::channel(None).0,
            dnd_requests: std::sync::Mutex::new(VecDeque::new()),
            dnd_changed: watch::channel(0).0,
            ui_changed,
            ssh_control_reconnect: watch::channel(()).0,
            view_change: Arc::new(AtomicBool::new(false)),
            pending_select_input: Arc::new(std::sync::Mutex::new(None)),
            pending_pane_sync,
            preview_resize_requests: std::sync::Mutex::new(HashMap::new()),
            images: Arc::new(std::sync::Mutex::new(TerminalImageCache::default())),
        }
    }

    pub(super) fn take_evicted_images(&self) -> Vec<Arc<gpui::RenderImage>> {
        self.images
            .lock()
            .ok()
            .map_or_else(Vec::new, |mut cache| cache.drain_evicted())
    }

    pub(super) fn ingest_terminal_image(&self, chunk: corvid_protocol::wire::TerminalImage) {
        let assembled = self
            .images
            .lock()
            .ok()
            .and_then(|mut cache| cache.assemble_chunk(chunk));
        let Some(((pane_id, image_id, generation), png_bytes)) = assembled else {
            return;
        };
        let Some(image) = super::image_cache::decode_png_to_render_image(&png_bytes) else {
            return;
        };
        if let Ok(mut cache) = self.images.lock()
            && cache.insert_decoded(&pane_id, image_id, generation, image)
        {
            self.screen_changed.send_replace(());
        }
    }

    pub(super) fn has_cached_image(&self, pane_id: &str, image_id: u32, generation: u64) -> bool {
        self.images
            .lock()
            .ok()
            .is_some_and(|cache| cache.has(pane_id, image_id, generation))
    }

    pub(super) fn cache_png_image(
        &self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        png_bytes: &[u8],
    ) {
        if self.has_cached_image(pane_id, image_id, generation) {
            return;
        }
        let Some(image) = super::image_cache::decode_png_to_render_image(png_bytes) else {
            return;
        };
        if let Ok(mut cache) = self.images.lock() {
            cache.insert_decoded(pane_id, image_id, generation, image);
        }
    }

    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshots.borrow())
    }

    // The Desktop client and inventory each have a dedicated caller thread and
    // at most one outstanding edit. GPUI only reads the published snapshot.
    pub(super) fn edit(&self, edit: impl FnOnce(&mut Snapshot) -> Changed + Send + 'static) {
        self.edit_releasing(None, edit);
    }

    pub(super) fn edit_releasing(
        &self,
        release: Option<ViewChange>,
        edit: impl FnOnce(&mut Snapshot) -> Changed + Send + 'static,
    ) {
        let (committed, confirmation) = blocking::sync_channel(1);
        self.edits
            .try_send((Box::new(edit), release, committed))
            .unwrap_or_else(|_| panic!("Desktop state actor unavailable"));
        confirmation.recv().expect("Desktop state actor stopped");
    }

    pub(super) fn update_ui(&self, edit: impl FnOnce(&mut Ui) + Send + 'static) {
        self.update_ui_releasing(None, edit);
    }

    pub(super) fn update_ui_releasing(
        &self,
        release: Option<ViewChange>,
        edit: impl FnOnce(&mut Ui) + Send + 'static,
    ) {
        self.edit_releasing(release, move |state| {
            edit(Arc::make_mut(&mut state.ui));
            Changed::Ui
        });
    }

    pub(super) fn reserve_view_change(&self) -> Option<ViewChange> {
        self.view_change
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(ViewChange {
            busy: Arc::clone(&self.view_change),
            changed: self.ui_changed.clone(),
            pending_select_input: Arc::clone(&self.pending_select_input),
            released: false,
        })
    }

    pub(super) fn arm_pending_select_input(&self, target: ViewSelection) {
        if let Ok(mut pending) = self.pending_select_input.lock() {
            *pending = Some(PendingSelectInput::new(target));
        }
        if let Ok(mut sync) = self.pending_pane_sync.lock() {
            *sync = None;
        }
    }

    pub(super) fn clear_pending_select_input(&self) {
        if let Ok(mut pending) = self.pending_select_input.lock() {
            *pending = None;
        }
        if let Ok(mut sync) = self.pending_pane_sync.lock() {
            *sync = None;
        }
    }

    pub(super) fn enqueue_pending_select_input(&self, bytes: Vec<u8>, paste: bool) -> bool {
        let Ok(mut guard) = self.pending_select_input.lock() else {
            return false;
        };
        let Some(pending) = guard.as_mut() else {
            return false;
        };
        if pending.created.elapsed() > PENDING_SELECT_TTL {
            *guard = None;
            return false;
        }
        if pending.items.len() >= MAX_PENDING_SELECT_ITEMS
            || pending.total_bytes.saturating_add(bytes.len()) > corvid_core::MAX_PASTE_BYTES
        {
            return false;
        }
        pending.total_bytes += bytes.len();
        pending.items.push_back((bytes, paste));
        true
    }

    pub(super) fn take_pending_select_input(&self, committed_pane: &str) -> Vec<(Vec<u8>, bool)> {
        let Ok(mut guard) = self.pending_select_input.lock() else {
            return Vec::new();
        };
        let Some(pending) = guard.take() else {
            return Vec::new();
        };
        if pending.target.pane_id != committed_pane
            || pending.created.elapsed() > PENDING_SELECT_TTL
        {
            return Vec::new();
        }
        pending.items.into_iter().collect()
    }

    pub(super) fn resolve_pane_sync(&self, stale_pane: &str, active_pane: &str) -> bool {
        let Ok(mut guard) = self.pending_pane_sync.lock() else {
            return false;
        };
        let Some(sync) = guard.as_ref() else {
            return false;
        };
        if sync.committed.elapsed() > PENDING_PANE_SYNC_TTL {
            *guard = None;
            return false;
        }
        sync.from_pane == stale_pane && sync.to_pane == active_pane
    }

    pub(super) fn acknowledge_pane_sync(&self, pane: &str) {
        if let Ok(mut guard) = self.pending_pane_sync.lock()
            && guard.as_ref().is_some_and(|sync| sync.to_pane == pane)
        {
            *guard = None;
        }
    }

    pub(super) fn claim_preview_resize(&self, pane: &str, view_epoch: u64, grid: Grid) -> bool {
        let Ok(mut requests) = self.preview_resize_requests.lock() else {
            return false;
        };
        if requests.get(pane).copied() == Some((view_epoch, grid)) {
            return false;
        }
        if requests.len() > MAX_CACHED_PANE_SCREENS * 2 {
            requests.clear();
        }
        requests.insert(pane.to_owned(), (view_epoch, grid));
        true
    }

    pub(super) fn unclaim_preview_resize(&self, pane: &str, view_epoch: u64, grid: Grid) {
        if let Ok(mut requests) = self.preview_resize_requests.lock()
            && requests.get(pane).copied() == Some((view_epoch, grid))
        {
            requests.remove(pane);
        }
    }

    #[cfg(test)]
    pub(super) fn apply_ansi(
        &self,
        pane_id: String,
        parser: &mut Decoder,
        ansi: &[u8],
        meta: corvid_protocol::TerminalFrameMeta,
    ) {
        self.apply_frame(pane_id, meta, || {
            parser.process(ansi);
            parser.screen().clone()
        });
    }

    pub(super) fn apply_ansi_with_wrapped_rows(
        &self,
        pane_id: String,
        parser: &mut Decoder,
        ansi: &[u8],
        wrapped_rows: &[u32],
        meta: corvid_protocol::TerminalFrameMeta,
    ) {
        self.apply_frame(pane_id, meta, || {
            parser.process(ansi);
            parser.set_wrapped_rows(wrapped_rows);
            parser.screen().clone()
        });
    }

    pub(super) fn apply_frame(
        &self,
        pane_id: String,
        meta: corvid_protocol::TerminalFrameMeta,
        decode: impl FnOnce() -> Screen,
    ) {
        // Decode on the connection worker before editing the published state.
        let screen = Arc::new(decode());
        self.publish_active_screen(pane_id, screen, meta);
    }

    pub(super) fn publish_active_screen(
        &self,
        pane_id: String,
        screen: Arc<Screen>,
        meta: corvid_protocol::TerminalFrameMeta,
    ) {
        self.publish_active_screen_with_cell_size(pane_id, screen, meta, None);
    }

    pub(super) fn publish_active_screen_with_cell_size(
        &self,
        pane_id: String,
        screen: Arc<Screen>,
        meta: corvid_protocol::TerminalFrameMeta,
        cell_size: Option<(u32, u32)>,
    ) {
        let cached_images = Arc::clone(&self.images);
        self.edit(move |state| {
            apply_active_screen_state(state, &cached_images, pane_id, screen, meta, cell_size);
            Changed::Screen
        });
    }

    pub(super) fn publish_pane_preview(&self, pane_id: String, screen: Arc<Screen>) {
        let cached_images = Arc::clone(&self.images);
        self.edit(move |state| {
            cache_pane_screen_with_images(state, &cached_images, pane_id, screen);
            Changed::Ui
        });
    }

    pub(super) fn publish_pane_preview_with_images(
        &self,
        pane_id: String,
        screen: Arc<Screen>,
        image_placements: Vec<corvid_protocol::wire::TerminalImagePlacement>,
        cell_size: Option<(u32, u32)>,
    ) {
        let cached_images = Arc::clone(&self.images);
        self.edit(move |state| {
            Arc::make_mut(&mut state.pane_images).insert(pane_id.clone(), image_placements);
            if let Some(size) = cell_size {
                Arc::make_mut(&mut state.pane_cell_sizes).insert(pane_id.clone(), size);
            }
            cache_pane_screen_with_images(state, &cached_images, pane_id, screen);
            Changed::Ui
        });
    }

    pub(super) fn evict_all_images(&self) {
        if let Ok(mut cache) = self.images.lock() {
            cache.evict_all();
        }
    }

    pub(super) fn evict_panes(&self, panes: &[String]) {
        if !panes.is_empty()
            && let Ok(mut cache) = self.images.lock()
        {
            for pane_id in panes {
                cache.remove_pane(pane_id);
            }
        }
    }

    pub(super) fn update_inventory(&self, inventory: Arc<Inventory>, removed_panes: Vec<String>) {
        self.update_inventory_releasing(inventory, removed_panes, None);
    }

    pub(super) fn update_inventory_releasing(
        &self,
        inventory: Arc<Inventory>,
        removed_panes: Vec<String>,
        release: Option<ViewChange>,
    ) {
        self.evict_panes(&removed_panes);
        self.edit_releasing(release, move |state| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.inventory = Some(inventory);
            if !removed_panes.is_empty() {
                let screens = Arc::make_mut(&mut state.pane_screens);
                let images = Arc::make_mut(&mut state.pane_images);
                let cell_sizes = Arc::make_mut(&mut state.pane_cell_sizes);
                let colors = Arc::make_mut(&mut state.pane_colors);
                for pane_id in &removed_panes {
                    screens.remove(pane_id);
                    images.remove(pane_id);
                    cell_sizes.remove(pane_id);
                    colors.remove(pane_id);
                }
                state.pane_order.retain(|id| !removed_panes.contains(id));
            }
            Changed::Ui
        });
    }

    #[cfg(test)]
    pub(super) fn publish_view(&self, edit: impl FnOnce(&mut Snapshot) + Send + 'static) {
        self.publish_view_releasing(None, edit);
    }

    pub(super) fn publish_view_releasing(
        &self,
        release: Option<ViewChange>,
        edit: impl FnOnce(&mut Snapshot) + Send + 'static,
    ) {
        self.clipboard.send_replace(None);
        if let Ok(mut queue) = self.dnd_requests.lock() {
            queue.clear();
        }
        self.edit_releasing(release, move |state| {
            edit(state);
            state.resize_base_revision = state.revision;
            state.view_epoch = state.view_epoch.wrapping_add(1);
            Changed::View
        });
    }

    /// Publishes a pure same-pane viewport resize without bumping `view_epoch`,
    /// resetting `resize_base_revision`, clearing `active_screen_ready`, or
    /// discarding pending clipboard/DnD events.
    pub(super) fn publish_resize_revision_releasing(
        &self,
        release: Option<ViewChange>,
        pane_id: String,
        changing: bool,
        revision: u64,
        cell_size: Option<(u32, u32)>,
    ) {
        self.edit_releasing(release, move |state| {
            if let Some(size) = cell_size {
                Arc::make_mut(&mut state.pane_cell_sizes).insert(pane_id, size);
            }
            Arc::make_mut(&mut state.ui).changing = changing;
            state.revision = revision;
            Changed::Ui
        });
    }

    pub(super) fn publish_clipboard(&self, text: String) {
        let snapshot = self.snapshot();
        if snapshot.ui.can_write()
            && !snapshot.ui.changing
            && corvid_protocol::valid_clipboard_text(&text)
        {
            self.clipboard.send_replace(Some(ClipboardWrite {
                view_epoch: snapshot.view_epoch,
                text,
            }));
        }
    }

    pub(super) fn publish_notification(
        &self,
        notification: corvid_protocol::wire::TerminalNotification,
    ) {
        let snapshot = self.snapshot();
        if snapshot.ui.can_write()
            && !snapshot.ui.changing
            && corvid_protocol::valid_terminal_notification(&notification)
        {
            self.notifications
                .send_replace(Some(TerminalNotificationEvent {
                    view_epoch: snapshot.view_epoch,
                    notification,
                }));
        }
    }

    pub(super) fn publish_dnd_request(&self, request: corvid_protocol::wire::TerminalDndRequest) {
        let snapshot = self.snapshot();
        if snapshot.ui.can_write()
            && !snapshot.ui.changing
            && let Ok(mut queue) = self.dnd_requests.lock()
        {
            while queue.len() >= MAX_PENDING_DND_REQUESTS {
                queue.pop_front();
            }
            queue.push_back((snapshot.view_epoch, request));
            self.dnd_changed.send_modify(|seq| {
                *seq = seq.wrapping_add(1);
            });
        }
    }
}

pub(super) struct ViewChange {
    pub(super) busy: Arc<AtomicBool>,
    pub(super) changed: watch::Sender<()>,
    pub(super) pending_select_input: Arc<std::sync::Mutex<Option<PendingSelectInput>>>,
    pub(super) released: bool,
}

impl ViewChange {
    fn release_without_notify(mut self) {
        self.released = true;
        self.busy.store(false, Ordering::Release);
    }
}

impl Drop for ViewChange {
    fn drop(&mut self) {
        if !self.released {
            if let Ok(mut pending) = self.pending_select_input.lock() {
                *pending = None;
            }
            self.busy.store(false, Ordering::Release);
            self.changed.send_replace(());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CreateLaunch {
    pub(crate) argv: Vec<String>,
    pub(crate) split_before: bool,
}

pub(super) enum Action {
    Rename(corvid_protocol::wire::RenameView),
    ReorderTab {
        view_epoch: u64,
        command: ReorderTab,
    },
    Input {
        view_epoch: u64,
        revision: u64,
        bytes: Vec<u8>,
        paste: bool,
    },
    UpdateTerminalColors(corvid_protocol::wire::TerminalColors),
    ResizePane {
        view_epoch: u64,
        pane_id: String,
        grid: Grid,
    },
    Change {
        action: Box<Action>,
        view_epoch: u64,
        reservation: ViewChange,
    },
    ReadHistory(HistoryRead),
    DisconnectOthers(u64),
    Select(ViewSelection, bool),
    Create(
        corvid_protocol::wire::create_view::Target,
        Option<CreateLaunch>,
    ),
    CreatePluginPane {
        target: corvid_protocol::wire::create_view::Target,
        plugin_pane: corvid_protocol::wire::PluginPaneCreate,
        reply: oneshot::Sender<Result<ViewSelection, corvid_protocol::ProtocolFault>>,
    },
    UpdatePluginPane(corvid_protocol::wire::UpdatePluginPane),
    RearrangeTabPanes(corvid_protocol::wire::RearrangeTabPanes),
    SetTabAutoTitle(corvid_protocol::wire::SetTabAutoTitle),
    Close(CloseView),
    RestartTerminal(ViewSelection),
    FocusTerminal(FocusRequest),
    CommitNavigation,
    UpgradeDaemon,
}

pub(super) fn apply_active_screen_state(
    state: &mut Snapshot,
    cached_images: &std::sync::Mutex<TerminalImageCache>,
    pane_id: String,
    screen: Arc<Screen>,
    meta: corvid_protocol::TerminalFrameMeta,
    cell_size: Option<(u32, u32)>,
) {
    let images = meta.image_placements.clone();
    let colors = meta.terminal_colors.clone();
    state.meta = meta;
    state.active_screen_ready = true;
    Arc::make_mut(&mut state.pane_images).insert(pane_id.clone(), images);
    let pane_colors = Arc::make_mut(&mut state.pane_colors);
    if let Some(colors) = colors {
        pane_colors.insert(pane_id.clone(), colors);
    } else {
        pane_colors.remove(&pane_id);
    }
    if let Some(size) = cell_size {
        Arc::make_mut(&mut state.pane_cell_sizes).insert(pane_id.clone(), size);
    }
    cache_pane_screen_with_images(state, cached_images, pane_id, screen);
}

pub(super) fn publish_attached_view(
    state: &mut Snapshot,
    images: &std::sync::Mutex<TerminalImageCache>,
    selected: ViewSelection,
    terminal_id: String,
    changing: bool,
    revision: u64,
    cell_size: Option<(u32, u32)>,
) {
    let pane_id = selected.pane_id.clone();
    let ui = Arc::make_mut(&mut state.ui);
    let preserve_cached_screens = ui.reconnecting
        && ui.selected.as_ref() == Some(&selected)
        && ui.terminal_id.as_deref() == (!terminal_id.is_empty()).then_some(terminal_id.as_str());
    if !ui.connected && !preserve_cached_screens {
        if let Ok(mut cache) = images.lock() {
            cache.evict_all();
        }
        Arc::make_mut(&mut state.pane_screens).clear();
        Arc::make_mut(&mut state.pane_images).clear();
        Arc::make_mut(&mut state.pane_cell_sizes).clear();
        Arc::make_mut(&mut state.pane_colors).clear();
        state.pane_order.clear();
    }
    if let Some(size) = cell_size {
        Arc::make_mut(&mut state.pane_cell_sizes).insert(pane_id, size);
    }
    ui.selected = Some(selected);
    ui.terminal_id = (!terminal_id.is_empty()).then_some(terminal_id);
    ui.connected = true;
    ui.reconnecting = false;
    ui.reconnect_target = None;
    ui.changing = changing;
    ui.message = "Attached to Corvid daemon".into();
    state.revision = revision;
    state.active_screen_ready = false;
}

pub(super) struct HistoryRead {
    pub(super) view_epoch: u64,
    pub(super) revision: u64,
    pub(super) shell_only: bool,
    pub(super) reply: oneshot::Sender<HistoryReply>,
}

#[cfg(test)]
mod grid_tests {
    use std::sync::Arc;

    use corvid_async::{mpsc, watch};

    use super::super::{
        Destination, Grid, Inventory, MouseAction, MouseButtonCode, MouseEventReport, Session,
        mouse_report_with_pixels, wheel_report_with_pixels,
    };
    use super::Shared;

    #[test]
    fn matches_viewport_propagates_initial_cell_size_and_respects_legacy_daemons() {
        let initial = Grid::new(26, 112);
        let measured = Grid::with_cell_size(26, 112, 8, 16);

        assert!(!initial.matches_viewport(measured, true));
        assert!(measured.matches_viewport(measured, true));
        assert!(initial.matches_viewport(measured, false));
        assert!(measured.matches_viewport(Grid::new(26, 112), true));
    }

    #[test]
    fn dnd_request_queue_preserves_consecutive_requests_in_fifo_order() {
        let runtime = corvid_async::task::SharedWorker::new("dnd-queue-test").unwrap();
        let shared = Arc::new(Shared::new(&Destination::DirectLocal, &runtime));
        shared.publish_view(|state| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.connected = true;
            ui.direct_mode = true;
            ui.changing = false;
            ui.selected = Some(corvid_protocol::wire::ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t1".into(),
                pane_id: "p1".into(),
            });
        });

        let req1 = corvid_protocol::wire::TerminalDndRequest {
            pane_id: "p1".into(),
            mime_index: 1,
            uri_index: 0,
            finish_op: None,
            dir_handle: None,
        };
        let req2 = corvid_protocol::wire::TerminalDndRequest {
            pane_id: "p1".into(),
            mime_index: 2,
            uri_index: 1,
            finish_op: None,
            dir_handle: None,
        };
        let req3 = corvid_protocol::wire::TerminalDndRequest {
            pane_id: "p1".into(),
            mime_index: 0,
            uri_index: 0,
            finish_op: Some(1),
            dir_handle: None,
        };
        shared.publish_dnd_request(req1.clone());
        shared.publish_dnd_request(req2.clone());
        shared.publish_dnd_request(req3.clone());

        let session = Session {
            shared,
            actions: mpsc::channel(1).0,
            size: watch::channel((0, 0, Grid::new(2, 2))).0,
        };
        assert_eq!(session.take_dnd_request("p1"), Some(req1));
        assert_eq!(session.take_dnd_request("p1"), Some(req2));
        assert_eq!(session.take_dnd_request("p1"), Some(req3));
        assert_eq!(session.take_dnd_request("p1"), None);
    }

    #[test]
    fn sgr_pixels_mouse_encodes_pixel_coordinates_for_mouse_and_wheel() {
        let press = mouse_report_with_pixels(
            corvid_protocol::wire::WheelEncoding::Sgr,
            true,
            MouseEventReport {
                button: MouseButtonCode::Left,
                action: MouseAction::Press,
                cell: (2, 4),
                pixel: Some((145, 72)),
                modifiers: 0,
            },
        )
        .unwrap();
        assert_eq!(press, b"\x1b[<0;145;72M");

        let release = mouse_report_with_pixels(
            corvid_protocol::wire::WheelEncoding::Sgr,
            true,
            MouseEventReport {
                button: MouseButtonCode::Left,
                action: MouseAction::Release,
                cell: (2, 4),
                pixel: Some((145, 72)),
                modifiers: 0,
            },
        )
        .unwrap();
        assert_eq!(release, b"\x1b[<0;145;72m");

        let cell_fallback = mouse_report_with_pixels(
            corvid_protocol::wire::WheelEncoding::Sgr,
            false,
            MouseEventReport {
                button: MouseButtonCode::Left,
                action: MouseAction::Press,
                cell: (2, 4),
                pixel: Some((145, 72)),
                modifiers: 0,
            },
        )
        .unwrap();
        assert_eq!(cell_fallback, b"\x1b[<0;5;3M");

        let wheel = wheel_report_with_pixels(
            corvid_protocol::wire::WheelEncoding::Sgr,
            true,
            (2, 4),
            Some((145, 72)),
            -1,
            0,
        )
        .unwrap();
        assert_eq!(wheel, b"\x1b[<64;145;72M");
    }

    #[test]
    fn split_pane_image_placements_persist_across_focus_switch_and_clear_on_removal() {
        use corvid_protocol::ansi_screen::Screen;
        use corvid_protocol::wire::ViewSelection;
        use image::ImageEncoder;

        let runtime = corvid_async::task::SharedWorker::new("split-images-test").unwrap();
        let shared = Arc::new(Shared::new(&Destination::Local, &runtime));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[255, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        shared.cache_png_image("p1", 7, 1, &png);
        shared.cache_png_image("p2", 8, 1, &png);

        let p1_placement = corvid_protocol::wire::TerminalImagePlacement {
            image_id: 7,
            image_generation: 1,
            grid_cols: 1,
            grid_rows: 1,
            ..Default::default()
        };
        let p2_placement = corvid_protocol::wire::TerminalImagePlacement {
            image_id: 8,
            image_generation: 1,
            grid_cols: 1,
            grid_rows: 1,
            ..Default::default()
        };

        shared.publish_view(|state| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.connected = true;
            ui.selected = Some(ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t1".into(),
                pane_id: "p1".into(),
            });
        });
        shared.publish_active_screen(
            "p1".into(),
            Arc::new(Screen::new(Grid::new(4, 4).rows, Grid::new(4, 4).cols)),
            corvid_protocol::TerminalFrameMeta {
                image_placements: vec![p1_placement],
                ..Default::default()
            },
        );

        // Switch focus to p2; p1's image placement remains available for split rendering.
        shared.publish_view(|state| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.selected = Some(ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t1".into(),
                pane_id: "p2".into(),
            });
        });
        shared.publish_active_screen(
            "p2".into(),
            Arc::new(Screen::new(Grid::new(4, 4).rows, Grid::new(4, 4).cols)),
            corvid_protocol::TerminalFrameMeta {
                image_placements: vec![p2_placement],
                ..Default::default()
            },
        );

        let session = Session {
            shared: Arc::clone(&shared),
            actions: mpsc::channel(1).0,
            size: watch::channel((0, 0, Grid::new(2, 2))).0,
        };
        assert_eq!(session.resolved_image_placements("p1").len(), 1);
        assert_eq!(session.resolved_image_placements("p2").len(), 1);

        // Removing p1 clears its cached image placements.
        shared.update_inventory(Arc::new(Inventory::default()), vec!["p1".into()]);
        assert!(session.resolved_image_placements("p1").is_empty());
        assert_eq!(session.resolved_image_placements("p2").len(), 1);
    }
}
