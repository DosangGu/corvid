use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot};
use corvid_client::view_state::windows::{WindowRegistry, WindowState};

use crate::terminal::session::Destination;

pub(super) type StorageOperation = Box<dyn FnOnce(&WindowRegistry) + Send>;

#[derive(Clone)]
pub(super) struct WindowStorage(mpsc::Sender<StorageOperation>);

impl WindowStorage {
    pub(super) fn start(registry: WindowRegistry) -> Result<Self> {
        let (sender, mut incoming) = mpsc::channel::<StorageOperation>(16);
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

    pub(super) fn close(&self, state: WindowState) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send_blocking(Box::new(move |registry| {
                let _ = reply.send(registry.close(state));
            }))
            .map_err(|_| anyhow::anyhow!("Desktop window storage stopped"))?;
        result
            .blocking_recv()
            .context("Desktop window storage stopped")?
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
}
