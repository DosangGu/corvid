use std::path::PathBuf;

use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot, watch};
use corvid_client::view_state::windows::{WindowRegistry, WindowState};

use super::placement::{
    InitialPlacement, LAST_PLACEMENT_FILE, LoadOutcome, PLACEMENT_FILE, SavedWindowPlacement,
    load_placement, save_placement,
};
use crate::terminal::session::Destination;

pub(super) type StorageOperation = Box<dyn FnOnce(&WindowRegistry) + Send>;

#[derive(Clone)]
pub(super) struct WindowStorage(mpsc::Sender<StorageOperation>);

impl WindowStorage {
    pub(super) fn start(registry: WindowRegistry) -> Result<Self> {
        let (sender, mut incoming) = mpsc::channel::<StorageOperation>(64);
        std::thread::Builder::new()
            .name("corvid-window-storage".into())
            .spawn(move || {
                while let Some(operation) = incoming.blocking_recv() {
                    operation(&registry);
                }
            })?;
        Ok(Self(sender))
    }

    pub(super) fn request<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&WindowRegistry) -> Result<T> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let (reply, result) = oneshot::channel();
        self.0
            .try_send(Box::new(move |registry| {
                let _ = reply.send(operation(registry));
            }))
            .map_err(|_| anyhow::anyhow!("Desktop window storage is busy or stopped"))?;
        Ok(result)
    }

    pub(super) fn close(
        &self,
        state: WindowState,
        last_placement: Option<SavedWindowPlacement>,
    ) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send_blocking(Box::new(move |registry| {
                if let Some(placement) = last_placement
                    && let Err(error) =
                        save_placement(registry.root(), LAST_PLACEMENT_FILE, &placement)
                {
                    eprintln!("Could not save last Desktop window placement: {error:#}");
                }
                let _ = reply.send(registry.close(state));
            }))
            .map_err(|_| anyhow::anyhow!("Desktop window storage stopped"))?;
        result
            .blocking_recv()
            .context("Desktop window storage stopped")?
    }

    pub(super) fn save_placement(
        &self,
        window_dir: PathBuf,
        placement: SavedWindowPlacement,
        update_last: bool,
    ) {
        let _ = self.0.try_send(Box::new(move |registry| {
            if let Err(error) = save_placement(&window_dir, PLACEMENT_FILE, &placement) {
                eprintln!("Could not save Desktop window placement: {error:#}");
            }
            if update_last
                && let Err(error) = save_placement(registry.root(), LAST_PLACEMENT_FILE, &placement)
            {
                eprintln!("Could not save last Desktop window placement: {error:#}");
            }
        }));
    }

    pub(super) fn flush_placements(
        &self,
        entries: Vec<(PathBuf, SavedWindowPlacement)>,
        last_placement: Option<SavedWindowPlacement>,
    ) -> Option<watch::Receiver<()>> {
        if entries.is_empty() && last_placement.is_none() {
            return None;
        }
        let (done_tx, done_rx) = watch::channel(());
        let sent = self.0.try_send(Box::new(move |registry| {
            for (dir, placement) in entries {
                if let Err(error) = save_placement(&dir, PLACEMENT_FILE, &placement) {
                    eprintln!("Could not flush Desktop window placement: {error:#}");
                }
            }
            if let Some(placement) = last_placement
                && let Err(error) = save_placement(registry.root(), LAST_PLACEMENT_FILE, &placement)
            {
                eprintln!("Could not flush last Desktop window placement: {error:#}");
            }
            let _ = done_tx.send(());
        }));
        sent.ok().map(|()| done_rx)
    }
}

pub(super) fn load_initial_placement(
    registry: &WindowRegistry,
    state: &WindowState,
    allow_last_fallback: bool,
) -> InitialPlacement {
    match load_placement(state.directory(), PLACEMENT_FILE) {
        LoadOutcome::Loaded(placement) => InitialPlacement::Exact {
            placement,
            from_window_file: true,
        },
        LoadOutcome::UnsupportedSchema(_) => InitialPlacement::Default,
        LoadOutcome::Missing => {
            if allow_last_fallback
                && let LoadOutcome::Loaded(last) =
                    load_placement(registry.root(), LAST_PLACEMENT_FILE)
            {
                InitialPlacement::Exact {
                    placement: last,
                    from_window_file: false,
                }
            } else {
                InitialPlacement::Default
            }
        }
    }
}

pub(super) fn load_last_placement(registry: &WindowRegistry) -> Option<SavedWindowPlacement> {
    match load_placement(registry.root(), LAST_PLACEMENT_FILE) {
        LoadOutcome::Loaded(placement) => Some(placement),
        LoadOutcome::Missing | LoadOutcome::UnsupportedSchema(_) => None,
    }
}

pub(super) fn daemon_startup_env() -> bool {
    std::env::var_os("CORVID_RUNTIME_DIR").is_some()
}

pub(super) fn plan_new_window(daemon_env: bool) -> (Option<Destination>, bool) {
    if daemon_env {
        (None, true)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

pub(super) fn plan_restored_window(
    first_launch: bool,
    has_saved: bool,
    daemon_env: bool,
) -> (Option<Destination>, bool) {
    if daemon_env {
        (None, !first_launch && !has_saved)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

pub(super) fn plan_reclaimed_window(
    has_saved: bool,
    daemon_env: bool,
) -> (Option<Destination>, bool) {
    if has_saved {
        (None, false)
    } else if daemon_env {
        (None, true)
    } else {
        (Some(Destination::DirectLocal), false)
    }
}

#[cfg(test)]
mod startup_plan_tests {
    use super::*;

    #[test]
    fn normal_startup_always_opens_local_direct_without_picker() {
        assert_eq!(
            plan_new_window(false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(true, false, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(false, true, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(
            plan_restored_window(false, false, false),
            (Some(Destination::DirectLocal), false)
        );
    }

    #[test]
    fn update_restore_preserves_saved_daemon_view_and_falls_back_to_local_direct() {
        assert_eq!(plan_reclaimed_window(true, false), (None, false));
        assert_eq!(
            plan_reclaimed_window(false, false),
            (Some(Destination::DirectLocal), false)
        );
        assert_eq!(plan_reclaimed_window(true, true), (None, false));
        assert_eq!(plan_reclaimed_window(false, true), (None, true));
    }

    #[test]
    fn daemon_env_preserves_picker_and_restore_semantics() {
        assert_eq!(plan_new_window(true), (None, true));
        assert_eq!(plan_restored_window(true, false, true), (None, false));
        assert_eq!(plan_restored_window(false, false, true), (None, true));
        assert_eq!(plan_restored_window(false, true, true), (None, false));
    }

    #[test]
    fn storage_flushes_restores_and_preserves_last_placement_across_window_close() {
        use super::super::placement::{SavedRect, SavedWindowMode};

        let temp = tempfile::tempdir().unwrap();
        let registry = WindowRegistry::new(temp.path().join("desktop-view"));
        let storage = WindowStorage::start(registry.clone()).unwrap();

        let state = registry.create().unwrap();
        let window_dir = state.directory().to_path_buf();
        let first = SavedWindowPlacement {
            schema_version: 1,
            mode: SavedWindowMode::Windowed,
            bounds: SavedRect {
                x: 120.0,
                y: 90.0,
                width: 1240.0,
                height: 760.0,
            },
            display_uuid: None,
            display_visible_bounds: None,
        };

        let mut flushed = storage
            .flush_placements(
                vec![(window_dir.clone(), first.clone())],
                Some(first.clone()),
            )
            .unwrap();
        corvid_async::task::block_on(async {
            let _ = flushed.changed().await;
        })
        .unwrap();

        assert_eq!(
            load_initial_placement(&registry, &state, false),
            InitialPlacement::Exact {
                placement: first.clone(),
                from_window_file: true,
            }
        );

        let closed_placement = SavedWindowPlacement {
            mode: SavedWindowMode::Maximized,
            ..first
        };
        storage
            .close(state, Some(closed_placement.clone()))
            .unwrap();

        assert!(
            !window_dir.exists(),
            "closing a window must remove its per-window directory including placement.json"
        );
        assert_eq!(
            load_last_placement(&registry),
            Some(closed_placement.clone())
        );

        let next = registry.create().unwrap();
        assert_eq!(
            load_initial_placement(&registry, &next, true),
            InitialPlacement::Exact {
                placement: closed_placement,
                from_window_file: false,
            }
        );
        assert_eq!(
            load_initial_placement(&registry, &next, false),
            InitialPlacement::Default
        );
    }
}
