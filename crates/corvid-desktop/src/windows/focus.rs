use corvid_async::oneshot;
use corvid_client::ControlEndpoint;
use gpui::App;
use uuid::Uuid;

use super::DesktopWindows;
use super::storage::load_last_placement;
use crate::terminal::session::focus::{FocusReply, FocusRequest};

impl DesktopWindows {
    pub(crate) fn route_plugin_focus(
        &self,
        host_id: Uuid,
        remote_epoch: Uuid,
        terminal_id: Uuid,
        peer_pid: Option<u32>,
        cx: &mut App,
    ) {
        let Some(endpoint) = self.0.host_router.endpoint_for_host(host_id) else {
            return;
        };
        let (request, done) =
            build_plugin_focus_request(host_id, remote_epoch, terminal_id, peer_pid);
        cx.background_executor()
            .spawn(async move {
                let _ = done.await;
            })
            .detach();
        self.route_plugin_focus_request(endpoint, request, cx);
    }

    fn route_plugin_focus_request(
        &self,
        endpoint: ControlEndpoint,
        request: FocusRequest,
        cx: &mut App,
    ) {
        if self.0.quitting.get() || request.result.is_closed() {
            return;
        }
        if self.0.entries.borrow().is_empty() {
            if self.0.opening.get() != 0 {
                request.result.finish();
                return;
            }
            let allocation = self.0.storage.request(|registry| {
                let state = registry.create()?;
                let last_placement = load_last_placement(registry);
                Ok((state, last_placement))
            });
            let windows = self.clone();
            self.complete_open(allocation, cx, move |state, mut cx| async move {
                let result = match state {
                    Ok((state, last_placement)) => {
                        let placement =
                            cx.update(|cx| windows.new_window_placement(last_placement, cx));
                        windows.open(state, None, true, placement, &mut cx).await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    request.result.finish();
                    eprintln!("Could not open a Desktop window: {error:#}");
                    return;
                }
                cx.update(|cx| windows.route_plugin_focus_request(endpoint, request, cx));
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
                    .update(cx, |view, _, _| view.plugin_focus_rank(&request.run))
                    .ok()?;
                Some(((rank, active == Some(handle.window_id()), id), handle))
            })
            .max_by_key(|(priority, _)| *priority);
        if let Some((_, handle)) = target {
            let _ = handle.update(cx, |view, window, cx| {
                view.route_plugin_focus_request(endpoint, request, window, cx)
            });
        } else {
            request.result.finish();
        }
    }

    pub(crate) fn activate_window_by_id(&self, window_id: Uuid, cx: &mut App) {
        let handle = self
            .0
            .entries
            .borrow()
            .get(&window_id)
            .map(|entry| entry.handle);
        if let Some(handle) = handle {
            let _ = handle.update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_terminal(window, cx);
            });
        }
    }
}

fn build_plugin_focus_request(
    host_id: Uuid,
    remote_epoch: Uuid,
    terminal_id: Uuid,
    peer_pid: Option<u32>,
) -> (FocusRequest, oneshot::Receiver<()>) {
    let (result, done) = oneshot::channel();
    (
        FocusRequest {
            run: crate::terminal::session::focus::FocusRunKey {
                host_id: host_id.to_string(),
                remote_epoch: remote_epoch.to_string(),
                terminal_id: terminal_id.to_string(),
            },
            result: FocusReply::with_peer_pid(result, peer_pid),
        },
        done,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_focus_request_keeps_reply_channel_open_while_receiver_lives() {
        let host_id = Uuid::new_v4();
        let remote_epoch = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let (request, done) =
            build_plugin_focus_request(host_id, remote_epoch, terminal_id, Some(42));

        assert!(!request.result.is_closed());
        assert_eq!(request.result.peer_pid(), Some(42));
        assert_eq!(request.run.host_id, host_id.to_string());
        assert_eq!(request.run.remote_epoch, remote_epoch.to_string());
        assert_eq!(request.run.terminal_id, terminal_id.to_string());
        drop(done);
        assert!(request.result.is_closed());
    }
}
