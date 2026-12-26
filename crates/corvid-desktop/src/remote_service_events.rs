use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use corvid_client::{ControlEndpoint, RemoteServiceStreamEvent};
use corvid_extension_host::ExtensionServerHandle;
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::ServiceProviderChanged;
use uuid::Uuid;

use crate::host_registry::HostRouter;

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

enum HostCommand {
    Sync,
    HostOnline,
    Shutdown,
}

struct HubState {
    desired: HashMap<Uuid, HashMap<String, Vec<String>>>,
    workers: HashMap<Uuid, async_channel::Sender<HostCommand>>,
}

#[derive(Clone)]
pub(crate) struct RemoteServiceEventHub {
    host_router: HostRouter,
    extension_handle: ExtensionServerHandle,
    state: Arc<Mutex<HubState>>,
}

impl RemoteServiceEventHub {
    pub(crate) fn new(host_router: HostRouter, extension_handle: ExtensionServerHandle) -> Self {
        Self {
            host_router,
            extension_handle,
            state: Arc::new(Mutex::new(HubState {
                desired: HashMap::new(),
                workers: HashMap::new(),
            })),
        }
    }

    pub(crate) fn subscribe(
        &self,
        host_id: Uuid,
        service_id: &str,
        topics: Vec<String>,
    ) -> Result<(), ProtocolFault> {
        let tx = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .desired
                .entry(host_id)
                .or_default()
                .insert(service_id.to_owned(), topics);
            self.ensure_worker_locked(&mut state, host_id)?
        };
        let _ = tx.try_send(HostCommand::Sync);
        Ok(())
    }

    pub(crate) fn unsubscribe(&self, host_id: Uuid, service_id: &str) {
        let (tx, stop_worker) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut empty = false;
            if let Some(services) = state.desired.get_mut(&host_id) {
                services.remove(service_id);
                empty = services.is_empty();
            }
            if empty {
                state.desired.remove(&host_id);
                (state.workers.remove(&host_id), true)
            } else {
                (state.workers.get(&host_id).cloned(), false)
            }
        };
        if let Some(tx) = tx {
            if stop_worker {
                let _ = tx.try_send(HostCommand::Shutdown);
                tx.close();
            } else {
                let _ = tx.try_send(HostCommand::Sync);
            }
        }
    }

    pub(crate) fn notify_host_online(&self, host_id: Uuid) {
        let tx = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.desired.contains_key(&host_id) {
                return;
            }
            state.workers.get(&host_id).cloned()
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(HostCommand::HostOnline);
        }
    }

    pub(crate) fn shutdown(&self) {
        let workers: Vec<_> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.desired.clear();
            state.workers.drain().map(|(_, tx)| tx).collect()
        };
        for tx in workers {
            let _ = tx.try_send(HostCommand::Shutdown);
            tx.close();
        }
    }

    fn ensure_worker_locked(
        &self,
        state: &mut HubState,
        host_id: Uuid,
    ) -> Result<async_channel::Sender<HostCommand>, ProtocolFault> {
        if let Some(tx) = state.workers.get(&host_id)
            && !tx.is_closed()
        {
            return Ok(tx.clone());
        }
        let runtime = crate::terminal::session::session_runtime().map_err(|err| {
            ProtocolFault::new("Internal", &format!("runtime init failed: {err}"))
        })?;
        let (tx, rx) = async_channel::bounded::<HostCommand>(64);
        let hub_state = Arc::clone(&self.state);
        let router = self.host_router.clone();
        let ext_handle = self.extension_handle.clone();
        runtime.spawn_local(move || async move {
            run_host_worker(host_id, router, ext_handle, hub_state, rx).await;
        });
        state.workers.insert(host_id, tx.clone());
        Ok(tx)
    }
}

fn drain_commands(cmd_rx: &async_channel::Receiver<HostCommand>) -> bool {
    loop {
        match cmd_rx.try_recv() {
            Ok(HostCommand::Sync | HostCommand::HostOnline) => continue,
            Ok(HostCommand::Shutdown) | Err(async_channel::TryRecvError::Closed) => return false,
            Err(async_channel::TryRecvError::Empty) => return true,
        }
    }
}

async fn run_host_worker(
    host_id: Uuid,
    router: HostRouter,
    ext_handle: ExtensionServerHandle,
    state: Arc<Mutex<HubState>>,
    cmd_rx: async_channel::Receiver<HostCommand>,
) {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if !drain_commands(&cmd_rx) {
            return;
        }
        let snapshot: HashMap<String, Vec<String>> = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.desired.get(&host_id) {
                Some(services) if !services.is_empty() => services.clone(),
                _ => return,
            }
        };

        let Some(endpoint) = router.endpoint_for_host(host_id) else {
            if !wait_for_retry(&cmd_rx, &mut backoff).await {
                return;
            }
            continue;
        };

        let connected =
            connect_and_stream(host_id, endpoint, &snapshot, &state, &ext_handle, &cmd_rx).await;

        if connected {
            emit_offline(&ext_handle, host_id, &state);
            backoff = INITIAL_BACKOFF;
        }
        if !drain_commands(&cmd_rx) {
            return;
        }
        let still_desired = {
            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .desired
                .get(&host_id)
                .is_some_and(|services| !services.is_empty())
        };
        if !still_desired {
            return;
        }
        if !wait_for_retry(&cmd_rx, &mut backoff).await {
            return;
        }
    }
}

async fn connect_and_stream(
    host_id: Uuid,
    endpoint: ControlEndpoint,
    initial_subs: &HashMap<String, Vec<String>>,
    state: &Arc<Mutex<HubState>>,
    ext_handle: &ExtensionServerHandle,
    cmd_rx: &async_channel::Receiver<HostCommand>,
) -> bool {
    let mut active = initial_subs.clone();
    let mut iter = active.iter();
    let Some((first_service, first_topics)) = iter.next() else {
        return false;
    };
    let Ok(mut stream) = endpoint
        .subscribe_remote_service_stream(
            Some("corvid.desktop"),
            Some(host_id),
            first_service,
            first_topics,
        )
        .await
    else {
        return false;
    };
    for (service_id, topics) in iter {
        if stream
            .subscribe(Some(host_id), service_id, topics)
            .await
            .is_err()
        {
            return false;
        }
    }

    loop {
        corvid_async::select! {
            _ = compio::time::sleep(KEEPALIVE_INTERVAL) => {
                if stream.ping().await.is_err() {
                    return true;
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Ok(HostCommand::Sync) => {
                        let desired = {
                            let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.desired.get(&host_id).cloned().unwrap_or_default()
                        };
                        if desired.is_empty() {
                            return false;
                        }
                        let removed: Vec<String> = active
                            .keys()
                            .filter(|svc| !desired.contains_key(*svc))
                            .cloned()
                            .collect();
                        for svc in removed {
                            if stream.unsubscribe(Some(host_id), &svc).await.is_err() {
                                return true;
                            }
                            active.remove(&svc);
                        }
                        for (svc, topics) in desired {
                            if active.get(&svc) != Some(&topics) {
                                if stream.subscribe(Some(host_id), &svc, &topics).await.is_err() {
                                    return true;
                                }
                                active.insert(svc, topics);
                            }
                        }
                    }
                    Ok(HostCommand::HostOnline) => {}
                    Ok(HostCommand::Shutdown) | Err(_) => return false,
                }
            }
            ev = stream.next_event() => {
                match ev {
                    Ok(Some(RemoteServiceStreamEvent::Events(batch))) => {
                        ext_handle.deliver_remote_service_events(host_id, batch);
                    }
                    Ok(Some(RemoteServiceStreamEvent::ProviderChanged(changed))) => {
                        ext_handle.deliver_remote_service_provider_changed(host_id, changed);
                    }
                    Ok(None) | Err(_) => return true,
                }
            }
        }
    }
}

fn emit_offline(ext_handle: &ExtensionServerHandle, host_id: Uuid, state: &Arc<Mutex<HubState>>) {
    let services: Vec<String> = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .desired
            .get(&host_id)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    };
    for service_id in services {
        ext_handle.deliver_remote_service_provider_changed(
            host_id,
            ServiceProviderChanged {
                service_id,
                available: false,
                provider_plugin_id: None,
                host_id: Some(host_id.to_string()),
            },
        );
    }
}

async fn wait_for_retry(
    cmd_rx: &async_channel::Receiver<HostCommand>,
    backoff: &mut Duration,
) -> bool {
    let delay = *backoff;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
    corvid_async::select! {
        _ = compio::time::sleep(delay) => true,
        cmd = cmd_rx.recv() => match cmd {
            Ok(HostCommand::HostOnline) => {
                *backoff = INITIAL_BACKOFF;
                true
            }
            Ok(HostCommand::Sync) => true,
            Ok(HostCommand::Shutdown) | Err(_) => false,
        }
    }
}
