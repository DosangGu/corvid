use std::collections::BTreeMap;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::app::signal::UiSignal;
use anyhow::{Context, Result};
use corvid_async::time::sleep;
use corvid_async::{mpsc, oneshot, watch};
use uuid::Uuid;

use crate::platform::Callbacks;
use corvid_agent_deck_ui::deck_core::model::{ConnectionState, DeckAttention};
use corvid_agent_deck_ui::deck_core::native::{Capabilities, NativeServices, Status};

#[cfg(test)]
mod tests;

#[derive(Clone, Default)]
pub struct View {
    pub status: String,
    pub capabilities: Capabilities,
}

pub struct Background {
    pub view: watch::Receiver<View>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Background {
    pub fn start<N: NativeServices>(
        updates: mpsc::Receiver<Update>,
        ctx: UiSignal,
        native: impl FnOnce(Callbacks) -> Result<N> + Send + 'static,
    ) -> Result<Self> {
        let (views, view) = watch::channel(View::default());
        let (stop, stopped) = oneshot::channel();
        let (started, ready) = std::sync::mpsc::sync_channel(1);
        let worker = corvid_async::task::worker("corvid-agent-deck-background", move |runtime| {
            runtime.block_on(async move {
                let channels = Channels {
                    views: views.clone(),
                    updates,
                    ctx: ctx.clone(),
                    started: started.clone(),
                    stopped,
                };
                if let Err(error) = run(channels, native).await {
                    let _ = started.try_send(Err(error.to_string()));
                    views.send_modify(|view| {
                        view.status = error.to_string();
                        view.capabilities = view.capabilities.stopped();
                    });
                    ctx.open();
                }
            });
        })?;
        let result = ready
            .recv_timeout(Duration::from_secs(10))
            .context("Agent Deck background startup timed out")
            .and_then(|result| result.map_err(anyhow::Error::msg));
        if let Err(error) = result {
            let _ = stop.send(());
            let _ = worker.join();
            return Err(error);
        }
        Ok(Self {
            view,
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Channels {
    views: watch::Sender<View>,
    updates: mpsc::Receiver<Update>,
    ctx: UiSignal,
    started: std::sync::mpsc::SyncSender<Result<(), String>>,
    stopped: oneshot::Receiver<()>,
}

async fn run<N: NativeServices>(
    channels: Channels,
    start_native: impl FnOnce(Callbacks) -> Result<N>,
) -> Result<()> {
    let Channels {
        views,
        updates: mut snapshot_rx,
        ctx,
        started,
        mut stopped,
    } = channels;
    let (issues, mut issue_rx) = watch::channel(None);
    let (capabilities, mut capability_rx) = watch::channel(Capabilities::default());
    let callbacks = Callbacks {
        issues,
        capabilities,
        signal: ctx.clone(),
    };
    let (native, issue) = match start_native(callbacks) {
        Ok(native) => (Some(native), String::new()),
        Err(error) => (None, error.to_string()),
    };
    let mut capabilities = *capability_rx.borrow_and_update();
    if native.is_none() {
        capabilities = capabilities.stopped();
    }
    views.send_replace(View {
        status: issue.clone(),
        capabilities,
    });
    let mut monitor = Monitor {
        hosts: BTreeMap::new(),
        native,
        capabilities,
        last_status: None,
        issue,
        views,
        ctx,
    };
    let _ = started.send(Ok(()));
    let mut capabilities_open = true;
    let mut issues_open = true;
    let mut snapshots_open = true;
    let startup_deadline = sleep(Duration::from_secs(5));
    corvid_async::pin!(startup_deadline);
    loop {
        let startup_pending = monitor.capabilities != monitor.capabilities.startup_timed_out();
        corvid_async::select! {
            _ = &mut stopped => return Ok(()),
            _ = &mut startup_deadline if startup_pending => {
                // A backend that never completes initialization cannot leave
                // its window hidden. A late readiness update can still recover.
                monitor.set_capabilities(monitor.capabilities.startup_timed_out());
                monitor.error("Native service initialization timed out".into());
            }
            result = snapshot_rx.recv() if snapshots_open => {
                match result {
                    Some(update) => monitor.snapshot(update),
                    None => snapshots_open = false,
                }
            }
            result = capability_rx.changed() if capabilities_open => {
                capabilities_open = result.is_ok();
                let next = if capabilities_open {
                    *capability_rx.borrow_and_update()
                } else {
                    (*capability_rx.borrow()).stopped()
                };
                if monitor.capabilities != next {
                    monitor.set_capabilities(next);
                }
            }
            result = issue_rx.changed() if issues_open => {
                issues_open = result.is_ok();
                if issues_open && let Some(issue) = issue_rx.borrow_and_update().clone() {
                    monitor.error(issue.to_string());
                }
            }
        }
    }
}

struct Monitor<N> {
    hosts: BTreeMap<Uuid, HostStatus>,
    native: Option<N>,
    capabilities: Capabilities,
    last_status: Option<Status>,
    issue: String,
    views: watch::Sender<View>,
    ctx: UiSignal,
}

#[derive(Default)]
struct HostStatus {
    connected: bool,
    unseen: usize,
    issue: String,
}

pub(crate) enum Update {
    Hosts(BTreeMap<Uuid, String>),
    Snapshot(Uuid, Result<DeckAttention, String>),
}

impl<N: NativeServices> Monitor<N> {
    fn snapshot(&mut self, update: Update) {
        let (host, result) = match update {
            Update::Hosts(hosts) => {
                self.hosts.retain(|id, _| hosts.contains_key(id));
                self.publish();
                return;
            }
            Update::Snapshot(host, result) => (host, result),
        };
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(issue) => {
                self.hosts.insert(
                    host,
                    HostStatus {
                        issue,
                        ..Default::default()
                    },
                );
                self.publish();
                return;
            }
        };
        let connected =
            snapshot.connection == ConnectionState::Ready && snapshot.control_generation.is_some();
        let issue = if !connected {
            "Waiting for host synchronization".into()
        } else {
            String::new()
        };
        self.hosts.insert(
            host,
            HostStatus {
                connected,
                unseen: snapshot.attention.len(),
                issue,
            },
        );
        self.publish();
    }

    fn publish(&mut self) {
        let mut issues = Vec::new();
        if !self.issue.is_empty() {
            issues.push(self.issue.clone());
        }
        for (id, host) in &self.hosts {
            if !host.issue.is_empty() {
                issues.push(format!(
                    "Host {}: {}",
                    &id.simple().to_string()[..8],
                    host.issue
                ));
            }
        }
        self.views.send_modify(|view| {
            view.status = issues.join("; ");
        });
        self.update_status();
        self.ctx.notify();
    }

    fn update_status(&mut self) {
        if !self.capabilities.status_icon.ready() {
            return;
        }
        let Some(native) = &mut self.native else {
            return;
        };
        let online = self.hosts.values().filter(|host| host.connected).count();
        let unseen: usize = self.hosts.values().map(|host| host.unseen).sum();
        let status = Status {
            text: format!("Corvid Agent Deck — {online} connected hosts — {unseen} unseen"),
            attention: unseen > 0,
        };
        if self.last_status.as_ref() != Some(&status) {
            match native.update_status(status.clone()) {
                Ok(()) => self.last_status = Some(status),
                Err(error) => self.error(error.to_string()),
            }
        }
    }

    fn set_capabilities(&mut self, next: Capabilities) {
        let lost_icon = self.capabilities.can_start_hidden() && !next.can_start_hidden();
        if self.capabilities.status_icon != next.status_icon {
            self.last_status = None;
        }
        self.capabilities = next;
        self.update_status();
        if lost_icon {
            self.ctx.open();
        }
        self.views.send_modify(|view| view.capabilities = next);
        self.ctx.notify();
    }

    fn error(&mut self, issue: String) {
        self.issue = issue;
        self.views
            .send_modify(|view| view.status = self.issue.clone());
        self.ctx.notify();
    }
}
