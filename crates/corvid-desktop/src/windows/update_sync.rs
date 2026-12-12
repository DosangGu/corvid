use std::rc::Rc;

use anyhow::{Context, Result};
use corvid_client::view_state::windows::WindowState;
use gpui::App;
use uuid::Uuid;

use super::{DesktopWindows, wait_for_shutdown};

impl DesktopWindows {
    pub fn apply_update(
        &self,
        apply: impl FnOnce() -> Result<corvid_update::Installed> + Send + 'static,
        applied: impl FnOnce(Result<corvid_update::Installed>, &mut App) + 'static,
        restart_failed: impl FnOnce(anyhow::Error, &mut App) + 'static,
        cx: &mut App,
    ) {
        if self.0.applying.replace(true) {
            applied(
                Err(anyhow::anyhow!("Another Desktop update is being applied")),
                cx,
            );
            return;
        }

        let windows = self.clone();
        let install = cx.background_executor().spawn(async move { apply() });
        cx.spawn(async move |cx| {
            let result = install.await;
            windows.0.applying.set(false);
            let replacement = result.as_ref().ok().cloned();
            cx.update(move |cx| {
                applied(result, cx);
                if let Some(installed) = replacement {
                    windows.restart(Rc::new(installed), restart_failed, cx);
                }
            });
        })
        .detach();
    }

    pub fn watch_installed_version(&self, cx: &mut App) {
        let Ok(Some(install)) = corvid_update::Installation::detect() else {
            return;
        };
        if install.root.is_none() {
            return;
        }
        if let Err(error) = install.resume_retirement() {
            eprintln!("Could not resume Corvid cleanup: {error:#}");
        }
        let windows = self.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            loop {
                executor.timer(std::time::Duration::from_secs(3)).await;
                let install = install.clone();
                let (replacement, pending) = executor
                    .spawn(async move {
                        (
                            install.selected_replacement(),
                            install.pending_retirement().is_some_and(|p| p.is_file()),
                        )
                    })
                    .await;
                cx.update(|cx| {
                    windows
                        .update_entity(cx)
                        .update(cx, |update, cx| update.show_pending_cleanup(pending, cx));
                    if let Ok(Some(next)) = replacement
                        && !windows.0.applying.get()
                        && !windows.0.quitting.get()
                        && windows.0.failed_replacement.borrow().as_ref() != Some(&next.executable)
                    {
                        windows.restart(
                            Rc::new(next),
                            |e, _| eprintln!("Could not switch Desktop versions: {e:#}"),
                            cx,
                        );
                    }
                });
            }
        })
        .detach();
    }

    pub fn restart(
        &self,
        installed: Rc<corvid_update::Installed>,
        failed: impl FnOnce(anyhow::Error, &mut App) + 'static,
        cx: &mut App,
    ) {
        if self.0.quitting.replace(true) {
            return;
        }
        let pending = self.start_shutdown();
        let windows = self.clone();
        let installed = (*installed).clone();
        let ids: Vec<_> = self
            .0
            .entries
            .borrow()
            .keys()
            .map(ToString::to_string)
            .collect();
        let args = vec![
            std::ffi::OsString::from("--state-dir"),
            self.0.settings.state_dir().to_path_buf().into_os_string(),
        ];
        #[cfg(windows)]
        let args = args.into_iter().chain([
            "--pipe-instance".into(),
            self.0.settings.pipe_instance().into(),
        ]);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            wait_for_shutdown(pending).await;
            cx.update(|_| {
                for entry in windows.0.entries.borrow_mut().values_mut() {
                    entry.state.take();
                }
            });
            let target = installed.executable.clone();
            let started = executor
                .spawn(async move { installed.start_desktop_restoring(args, &ids) })
                .await;
            cx.update(|cx| {
                if let Err(error) = windows.finish_restart(started, cx) {
                    *windows.0.failed_replacement.borrow_mut() = Some(target);
                    failed(error, cx);
                }
            });
        })
        .detach();
    }

    fn finish_restart(&self, started: Result<()>, cx: &mut App) -> Result<()> {
        match started {
            Ok(()) => {
                self.quit_after_shutdown(cx);
                Ok(())
            }
            Err(error) => {
                let ids: Vec<_> = self.0.entries.borrow().keys().copied().collect();
                let reclaimed = self.0.storage.request(move |registry| {
                    Ok(ids
                        .into_iter()
                        .map(|id| (id, registry.reclaim(id)))
                        .collect::<Vec<_>>())
                });
                let windows = self.clone();
                cx.spawn(async move |cx| {
                    let states = match reclaimed {
                        Ok(reclaimed) => reclaimed
                            .await
                            .context("Desktop window storage stopped")
                            .and_then(|result| result),
                        Err(error) => Err(error),
                    };
                    cx.update(|cx| windows.resume_windows(states, cx));
                })
                .detach();
                Err(error)
            }
        }
    }
    fn resume_windows(&self, states: Result<Vec<(Uuid, Result<WindowState>)>>, cx: &mut App) {
        self.0.quitting.set(false);
        let states = match states {
            Ok(states) => states,
            Err(error) => {
                eprintln!("Could not reclaim Desktop windows: {error:#}");
                self.quit(cx);
                return;
            }
        };
        for (id, state) in states {
            let handle = {
                let mut entries = self.0.entries.borrow_mut();
                let Some(entry) = entries.get_mut(&id) else {
                    continue;
                };
                match state {
                    Ok(state) => {
                        entry.state = Some(state);
                        Ok(entry.handle)
                    }
                    Err(error) => {
                        eprintln!("Could not resume Desktop window: {error:#}");
                        let handle = entry.handle;
                        entries.remove(&id);
                        Err(handle)
                    }
                }
            };
            match handle {
                Ok(handle) => {
                    let _ = handle.update(cx, |view, window, cx| view.resume(window, cx));
                }
                Err(handle) => {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
        }
        if self.0.entries.borrow().is_empty() {
            self.quit(cx);
        } else if let Err(error) = self.start_plugin_services(cx) {
            eprintln!("Could not restart Desktop plugin services: {error:#}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use super::*;
    use corvid_extension_host::ExtensionHostSettings;
    use gpui::AppContext;

    #[test]
    fn applied_update_restarts_after_the_initiating_view_is_gone() -> Result<()> {
        let package = tempfile::tempdir()?;
        std::fs::write(package.path().join("package.json"), "{}")?;
        let desktop = package.path().join("corvid-desktop");
        std::fs::write(&desktop, "#!/bin/sh\n: > \"${0%/*}/restarted\"\n")?;
        std::fs::set_permissions(&desktop, std::fs::Permissions::from_mode(0o700))?;
        let cli = package.path().join("corvid");
        let windows =
            DesktopWindows::new(ExtensionHostSettings::from(package.path().join("state")))?;
        let timed_out = Rc::new(Cell::new(false));
        let expired = timed_out.clone();

        gpui_platform::headless().run(move |cx| {
            let owner = cx.new(|_| ());
            let view = owner.downgrade();
            windows.apply_update(
                move || {
                    Ok(corvid_update::Installed {
                        executable: cli,
                        message: String::new(),
                    })
                },
                move |result, _| {
                    assert!(view.upgrade().is_none());
                    assert!(result.is_ok());
                },
                |error, _| panic!("restart failed: {error:#}"),
                cx,
            );
            drop(owner);

            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                expired.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(!timed_out.get(), "Desktop did not quit after restarting");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !package.path().join("restarted").exists() {
            assert!(Instant::now() < deadline, "replacement Desktop did not run");
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}
