pub(crate) mod signal;

use std::rc::Rc;

use gpui::AppContext;

use crate::runtime::ai_agents_client::AiAgentsBridge;
use crate::runtime::background::Background;
use crate::runtime::catalog::Catalog;
use crate::shell;
use crate::ui::{DeckAssets, DeckView};
use signal::UiSignal;

pub(crate) struct Session {
    pub state_dir: std::path::PathBuf,
    pub background: Background,
    pub signal: UiSignal,
    pub catalog: Catalog,
    pub ai_agents: AiAgentsBridge,
}

pub(crate) fn run(session: Session, preferences: shell::Window) {
    #[cfg(target_os = "linux")]
    let application = gpui_platform::linux(gpui::WindowingModes::X11);
    #[cfg(not(target_os = "linux"))]
    let application = gpui_platform::application();
    application.with_assets(DeckAssets).run(move |cx| {
        shell::prepare();
        #[cfg(target_os = "macos")]
        cx.on_app_quit(|_| {
            crate::platform::shutdown_on_main();
            async {}
        })
        .detach();
        let session = Rc::new(session);
        let mut updates = session.signal.subscribe();
        let options = shell::options(&preferences, cx);
        let view_session = session.clone();
        let open_window = cx.open_window(options, move |window, cx| {
            cx.new(|cx| DeckView::new(view_session, preferences, window, cx))
        });

        // The application owns the connection and worker. Hiding a surface
        // leaves both running and keeps the desktop registration alive.
        cx.spawn(async move |cx| {
            let window = open_window.await.expect("could not open Corvid Agent Deck");
            let mut next_delay = cx.update(|cx| {
                window
                    .read_with(cx, |view, _| view.next_refresh_delay())
                    .ok()
                    .flatten()
            });
            loop {
                let tick = async {
                    match next_delay {
                        Some(delay) => cx.background_executor().timer(delay).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                corvid_async::select! {
                    result = updates.changed() => if result.is_err() { break },
                    _ = tick => {}
                }
                let updated = cx.update(|cx| {
                    if session.signal.quitting() {
                        cx.quit();
                        return None;
                    }
                    window
                        .update(cx, |view, window, cx| {
                            view.refresh(session.signal.take_presentation(), window, cx);
                            view.next_refresh_delay()
                        })
                        .ok()
                        .flatten()
                        .or_else(|| {
                            if window.read_with(cx, |_, _| ()).is_err() {
                                cx.quit();
                            }
                            None
                        })
                });
                if session.signal.quitting() {
                    break;
                }
                next_delay = updated;
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}
