use std::collections::{HashMap, VecDeque};
use std::thread::JoinHandle;

use futures_lite::StreamExt;
use zbus::zvariant::Value;

use super::{
    Availability, BackendCallbacks, NotificationBackend, NotificationCapabilities,
    NotificationError, NotificationId, NotificationRequest, escape_pango_markup,
};

const MAX_TRACKED_NOTIFICATIONS: usize = 128;

enum Command {
    Send(NotificationRequest),
    Dismiss(NotificationId),
    DismissAll,
    Shutdown,
}

pub(super) struct LinuxBackend {
    tx: async_channel::Sender<Command>,
    callbacks: BackendCallbacks,
    worker: Option<JoinHandle<()>>,
}

pub(super) fn start(callbacks: BackendCallbacks) -> Box<dyn NotificationBackend> {
    callbacks.set_capabilities(NotificationCapabilities {
        delivery: Availability::Starting,
        activation: Availability::Starting,
        dismissal: Availability::Starting,
        sound: Availability::Starting,
    });
    let (tx, rx) = async_channel::bounded::<Command>(64);
    let worker_callbacks = callbacks.clone();
    let worker = std::thread::Builder::new()
        .name("corvid-desktop-notifications".into())
        .spawn(move || {
            futures_lite::future::block_on(run_worker(rx, worker_callbacks));
        })
        .ok();
    if worker.is_none() {
        callbacks.set_capabilities(unavailable());
    }
    Box::new(LinuxBackend {
        tx,
        callbacks,
        worker,
    })
}

async fn run_worker(rx: async_channel::Receiver<Command>, callbacks: BackendCallbacks) {
    let Ok(connection) = zbus::Connection::session().await else {
        callbacks.set_capabilities(unavailable());
        return;
    };
    let Ok(proxy) = zbus::Proxy::new(
        &connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    else {
        callbacks.set_capabilities(unavailable());
        return;
    };
    let Ok(caps) = proxy
        .call::<_, _, Vec<String>>("GetCapabilities", &())
        .await
    else {
        callbacks.set_capabilities(unavailable());
        return;
    };

    let has_actions = caps.iter().any(|cap| cap == "actions");
    let has_sound = caps.iter().any(|cap| cap == "sound");
    let has_body_markup = caps.iter().any(|cap| cap == "body-markup");
    callbacks.set_capabilities(NotificationCapabilities {
        delivery: Availability::Ready,
        activation: if has_actions {
            Availability::Ready
        } else {
            Availability::Unavailable
        },
        dismissal: Availability::Ready,
        sound: if has_sound {
            Availability::Ready
        } else {
            Availability::Unavailable
        },
    });

    let Ok(mut action_stream) = proxy.receive_signal("ActionInvoked").await else {
        callbacks.set_capabilities(unavailable());
        return;
    };
    let Ok(mut closed_stream) = proxy.receive_signal("NotificationClosed").await else {
        callbacks.set_capabilities(unavailable());
        return;
    };

    let mut id_to_dbus: HashMap<NotificationId, u32> = HashMap::new();
    let mut dbus_to_id: HashMap<u32, NotificationId> = HashMap::new();
    let mut order: VecDeque<NotificationId> = VecDeque::new();

    loop {
        corvid_async::select! {
            command = rx.recv() => {
                match command {
                    Ok(Command::Send(request)) => {
                        let body = if has_body_markup {
                            escape_pango_markup(&request.body)
                        } else {
                            request.body.clone()
                        };
                        let replaces_id = id_to_dbus.get(&request.id).copied().unwrap_or(0);
                        let actions: Vec<&str> = if has_actions {
                            vec!["default", "Open"]
                        } else {
                            Vec::new()
                        };
                        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
                        hints.insert("desktop-entry", Value::from("corvid"));
                        if has_sound {
                            hints.insert("suppress-sound", Value::from(!request.sound));
                        }
                        if let Ok(dbus_id) = proxy
                            .call::<_, _, u32>(
                                "Notify",
                                &(
                                    "Corvid",
                                    replaces_id,
                                    "corvid",
                                    request.title.as_str(),
                                    body.as_str(),
                                    actions,
                                    hints,
                                    -1i32,
                                ),
                            )
                            .await
                        {
                            if let Some(old_dbus) = id_to_dbus.insert(request.id.clone(), dbus_id) {
                                dbus_to_id.remove(&old_dbus);
                            }
                            dbus_to_id.insert(dbus_id, request.id.clone());
                            order.retain(|existing| existing != &request.id);
                            order.push_back(request.id);
                            while order.len() > MAX_TRACKED_NOTIFICATIONS {
                                if let Some(evicted) = order.pop_front()
                                    && let Some(evicted_dbus) = id_to_dbus.remove(&evicted)
                                {
                                    dbus_to_id.remove(&evicted_dbus);
                                }
                            }
                        }
                    }
                    Ok(Command::Dismiss(id)) => {
                        if let Some(dbus_id) = id_to_dbus.remove(&id) {
                            dbus_to_id.remove(&dbus_id);
                            order.retain(|existing| existing != &id);
                            let _ = proxy.call::<_, _, ()>("CloseNotification", &(dbus_id,)).await;
                        }
                    }
                    Ok(Command::DismissAll) => {
                        let ids: Vec<u32> = dbus_to_id.keys().copied().collect();
                        id_to_dbus.clear();
                        dbus_to_id.clear();
                        order.clear();
                        for dbus_id in ids {
                            let _ = proxy.call::<_, _, ()>("CloseNotification", &(dbus_id,)).await;
                        }
                    }
                    Ok(Command::Shutdown) | Err(_) => {
                        let ids: Vec<u32> = dbus_to_id.keys().copied().collect();
                        for dbus_id in ids {
                            let _ = proxy.call::<_, _, ()>("CloseNotification", &(dbus_id,)).await;
                        }
                        break;
                    }
                }
            }
            signal = action_stream.next() => {
                let Some(message) = signal else {
                    break;
                };
                if let Ok((dbus_id, action)) = message.body().deserialize::<(u32, String)>()
                    && action == "default"
                    && let Some(id) = dbus_to_id.get(&dbus_id)
                {
                    callbacks.activate(&id.0);
                }
            }
            signal = closed_stream.next() => {
                let Some(message) = signal else {
                    break;
                };
                if let Ok((dbus_id, _reason)) = message.body().deserialize::<(u32, u32)>()
                    && let Some(id) = dbus_to_id.remove(&dbus_id)
                {
                    id_to_dbus.remove(&id);
                    order.retain(|existing| existing != &id);
                    callbacks.closed(&id.0);
                }
            }
        }
    }
    callbacks.set_capabilities(unavailable());
}

impl NotificationBackend for LinuxBackend {
    fn capabilities(&self) -> NotificationCapabilities {
        self.callbacks.current_capabilities()
    }

    fn send(&self, request: NotificationRequest) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().delivery.check()?;
        self.callbacks
            .register_target(request.id.clone(), request.target.clone());
        self.tx
            .try_send(Command::Send(request))
            .map_err(|error| match error {
                async_channel::TrySendError::Full(_) => NotificationError::QueueFull,
                async_channel::TrySendError::Closed(_) => NotificationError::Disconnected,
            })
    }

    fn dismiss(&self, id: &NotificationId) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().dismissal.check()?;
        self.tx
            .try_send(Command::Dismiss(id.clone()))
            .map_err(|error| match error {
                async_channel::TrySendError::Full(_) => NotificationError::QueueFull,
                async_channel::TrySendError::Closed(_) => NotificationError::Disconnected,
            })
    }

    fn dismiss_all(&self) -> Result<(), NotificationError> {
        let _ = self.tx.try_send(Command::DismissAll);
        Ok(())
    }
}

impl Drop for LinuxBackend {
    fn drop(&mut self) {
        let _ = self.tx.try_send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn unavailable() -> NotificationCapabilities {
    NotificationCapabilities {
        delivery: Availability::Unavailable,
        activation: Availability::Unavailable,
        dismissal: Availability::Unavailable,
        sound: Availability::Unavailable,
    }
}
