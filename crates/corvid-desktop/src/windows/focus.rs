use std::collections::HashMap;

use anyhow::Result;
use corvid_async::{mpsc, oneshot};
use corvid_client::ControlEndpoint;
use corvid_client::view_state::windows::WindowRegistry;
use corvid_companion::monitor::Scope;
use corvid_presentation::desktop_focus::{FocusRequest, serve_routed};
use gpui::App;
use uuid::Uuid;

use super::DesktopWindows;

impl DesktopWindows {
    pub fn listen_for_deck(&self, cx: &mut App) -> Result<()> {
        let (requests, mut incoming) = mpsc::channel(8);
        let state = self.0.settings.state_dir().to_path_buf();
        corvid_async::task::worker("corvid-desktop-focus", move |runtime| {
            runtime.block_on(listen_for_deck(state, requests));
        })?;
        let windows = self.clone();
        cx.spawn(async move |cx| {
            while let Some((endpoint, request)) = incoming.recv().await {
                cx.update(|cx| windows.route_deck_focus(endpoint, request, cx));
            }
        })
        .detach();
        Ok(())
    }

    pub(crate) fn route_plugin_focus(
        &self,
        host_id: Uuid,
        remote_epoch: Uuid,
        agent_run_id: Uuid,
        cx: &mut App,
    ) {
        let endpoint = self.0.plugins.borrow().as_ref().and_then(|services| {
            services
                .host_endpoints
                .lock()
                .expect("desktop host_endpoints lock")
                .get(&host_id)
                .cloned()
        });
        let Some(endpoint) = endpoint else {
            return;
        };
        let (request, done) = build_plugin_focus_request(host_id, remote_epoch, agent_run_id);
        cx.background_executor()
            .spawn(async move {
                let _ = done.await;
            })
            .detach();
        self.route_deck_focus(endpoint, request, cx);
    }

    fn route_deck_focus(&self, endpoint: ControlEndpoint, request: FocusRequest, cx: &mut App) {
        if self.0.quitting.get() || request.result.is_closed() {
            return;
        }
        if self.0.entries.borrow().is_empty() {
            if self.0.opening.get() != 0 {
                let _ = request
                    .result
                    .send(Err("Desktop is opening a window. Try again.".into()));
                return;
            }
            let allocation = self.0.storage.request(WindowRegistry::create);
            let windows = self.clone();
            self.complete_open(allocation, cx, move |state, cx| {
                if let Err(error) = state.and_then(|state| windows.open(state, None, true, cx)) {
                    let _ = request
                        .result
                        .send(Err("Could not open a Desktop window.".into()));
                    eprintln!("Could not open a Desktop window: {error:#}");
                    return;
                }
                windows.route_deck_focus(endpoint, request, cx);
            });
            return;
        }
        let active = cx.active_window().map(|window| window.window_id());
        let handles: Vec<_> = self
            .0
            .entries
            .borrow()
            .iter()
            .map(|(id, entry)| (*id, entry.handle))
            .collect();
        let target = handles
            .into_iter()
            .filter_map(|(id, handle)| {
                let rank = handle
                    .update(cx, |view, _, _| view.deck_focus_rank(&request.run))
                    .ok()?;
                Some(((rank, active == Some(handle.window_id()), id), handle))
            })
            .max_by_key(|(priority, _)| *priority);
        if let Some((_, handle)) = target {
            let _ = handle.update(cx, |view, window, cx| {
                view.route_deck_focus(endpoint, request, window, cx)
            });
        } else {
            let _ = request
                .result
                .send(Err("No Desktop window is available.".into()));
        }
    }
}

fn build_plugin_focus_request(
    host_id: Uuid,
    remote_epoch: Uuid,
    agent_run_id: Uuid,
) -> (
    FocusRequest,
    oneshot::Receiver<Result<(), corvid_presentation::desktop_focus::FocusFailure>>,
) {
    let (result, done) = oneshot::channel();
    (
        FocusRequest {
            run: corvid_protocol::wire::PresentedRunKey {
                host_id: host_id.to_string(),
                remote_epoch: remote_epoch.to_string(),
                agent_run_id: agent_run_id.to_string(),
            },
            result: result.into(),
        },
        done,
    )
}

async fn listen_for_deck(
    state: std::path::PathBuf,
    requests: mpsc::Sender<(ControlEndpoint, FocusRequest)>,
) {
    let mut listeners = HashMap::new();
    loop {
        if let Ok(scopes) = corvid_companion::monitor::discover(&state) {
            let mut current = HashMap::new();
            for scope in scopes {
                let controller = scope.config.controller_id;
                if current.contains_key(&controller) {
                    continue;
                }
                let listener = match listeners.remove(&controller) {
                    Some(listener)
                        if !corvid_async::task::JoinHandle::<()>::is_finished(&listener) =>
                    {
                        listener
                    }
                    _ => corvid_async::task::spawn(serve_deck_scope(scope, requests.clone())),
                };
                current.insert(controller, listener);
            }
            for listener in listeners.into_values() {
                listener.abort();
            }
            listeners = current;
        }
        corvid_async::select! {
            _ = requests.closed() => break,
            _ = corvid_async::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
}

async fn serve_deck_scope(scope: Scope, requests: mpsc::Sender<(ControlEndpoint, FocusRequest)>) {
    let (focus, mut incoming) = mpsc::channel::<FocusRequest>(1);
    let listener = serve_routed(scope.config.host_id, scope.config.controller_id, focus);
    corvid_async::pin!(listener);
    loop {
        corvid_async::select! {
            _ = &mut listener => break,
            _ = requests.closed() => break,
            request = incoming.recv() => {
                let Some(request) = request else { break };
                match scope.control_endpoint() {
                    Ok(endpoint) => {
                        if let Err(error) = requests.try_send((endpoint, request)) {
                            let (_, request) = error.into_inner();
                            let _ = request.result.send(Err("Desktop is busy. Try again.".into()));
                        }
                    }
                    Err(_) => {
                        let _ = request.result.send(Err("Could not read the agent host connection.".into()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_focus_request_keeps_reply_channel_open_while_receiver_lives() {
        let host_id = Uuid::new_v4();
        let remote_epoch = Uuid::new_v4();
        let agent_run_id = Uuid::new_v4();
        let (request, done) = build_plugin_focus_request(host_id, remote_epoch, agent_run_id);

        assert!(!request.result.is_closed());
        assert_eq!(request.run.host_id, host_id.to_string());
        assert_eq!(request.run.remote_epoch, remote_epoch.to_string());
        assert_eq!(request.run.agent_run_id, agent_run_id.to_string());
        drop(done);
        assert!(request.result.is_closed());
    }
}
