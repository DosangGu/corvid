use std::rc::Rc;

use gpui::{App, Context, IntoElement, Render, Task, Window};

use crate::windows::DesktopWindows;

mod state;
mod view;

use state::{Failure, Phase, State};

pub(crate) struct DesktopUpdate {
    state: State,
    task: Option<Task<()>>,
    windows: DesktopWindows,
}

impl DesktopUpdate {
    pub(crate) fn new(windows: DesktopWindows) -> Self {
        Self {
            state: State::default(),
            task: None,
            windows,
        }
    }

    pub(crate) fn show_pending_cleanup(&mut self, pending: bool, cx: &mut Context<Self>) {
        if self.state.cleanup_pending != pending {
            self.state.cleanup_pending = pending;
            cx.notify();
        }
    }

    pub(crate) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if !self.state.start_check() {
            return;
        }
        let check = cx
            .background_executor()
            .spawn(async { corvid_update::check(None) });
        self.task = Some(cx.spawn(async move |view, cx| {
            let result = check.await;
            let _ = view.update(cx, |view, cx| {
                view.state.checked(result);
                view.task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn download_update(&mut self, cx: &mut Context<Self>) {
        let Some((installation, release)) = self.state.start_install() else {
            return;
        };
        let install = cx
            .background_executor()
            .spawn(async move { installation.prepare(&release, |_| {}) });
        self.task = Some(cx.spawn(async move |view, cx| {
            let result = install.await;
            let _ = view.update(cx, |view, cx| {
                view.state.prepared(result);
                view.task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn restart_updated_desktop(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.state.phase != Phase::Ready {
            return;
        }
        let owner = cx.entity().downgrade();
        let restart_failed = move |error: anyhow::Error, cx: &mut App| {
            let detail = format!("{error:#}");
            if owner
                .update(cx, |view, cx| {
                    view.state.error = Some(Failure {
                        summary: "Could not restart Desktop. Try again or reopen Corvid.",
                        detail: detail.clone(),
                    });
                    cx.notify();
                })
                .is_err()
            {
                eprintln!("Could not restart Desktop: {detail}");
            }
        };
        if let Some(prepared) = self.state.prepared.clone() {
            self.state.phase = Phase::Installing;
            self.state.error = None;
            let owner = cx.entity().downgrade();
            self.windows.apply_update(
                move || prepared.apply(),
                move |result, cx| {
                    if let Err(error) = &result
                        && owner.upgrade().is_none()
                    {
                        eprintln!("Could not apply the Desktop update: {error:#}");
                    }
                    let _ = owner.update(cx, |view, cx| {
                        view.state.installed(result);
                        view.task = None;
                        cx.notify();
                    });
                },
                restart_failed,
                cx,
            );
            cx.notify();
        } else if let Some(installed) = &self.state.installed {
            self.state.error = None;
            cx.notify();
            self.windows
                .restart(Rc::clone(installed), restart_failed, cx);
        }
    }
}

impl Render for DesktopUpdate {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_menu(cx)
    }
}
