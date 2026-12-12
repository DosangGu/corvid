use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_async::time::timeout;
use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
};
use corvid_protocol::COMMAND_TIMEOUT;

use super::*;

struct FakeNative {
    _callbacks: Callbacks,
}

impl NativeServices for FakeNative {
    fn update_status(&mut self, _: Status) -> Result<(), NativeError> {
        Err(NativeError::Unsupported)
    }

    async fn notify(&mut self, _: Notice, _: bool) -> Result<(), NativeError> {
        Err(NativeError::Rejected(
            "fixture notification rejected".into(),
        ))
    }

    async fn set_login_startup(&mut self, _: bool) -> Result<(), NativeError> {
        Err(NativeError::Unsupported)
    }
}

fn start_fixture(
    start: impl FnOnce(Callbacks) -> Result<FakeNative> + Send + 'static,
) -> Result<(tempfile::TempDir, Background, UiSignal)> {
    start_fixture_with_bridge(
        crate::runtime::ai_agents_client::AiAgentsBridge::disconnected(),
        UiSignal::default(),
        start,
    )
}

fn start_fixture_with_bridge(
    bridge: AiAgentsBridge,
    signal: UiSignal,
    start: impl FnOnce(Callbacks) -> Result<FakeNative> + Send + 'static,
) -> Result<(tempfile::TempDir, Background, UiSignal)> {
    #[cfg(not(windows))]
    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    #[cfg(windows)]
    let root = tempfile::tempdir()?;
    let data_dir = root.path().join("data");
    fs::create_dir_all(&data_dir)?;
    let (_, updates) = mpsc::channel(1);
    let background = Background::start(data_dir, updates, signal.clone(), bridge, start)?;
    Ok((root, background, signal))
}

#[test]
fn native_start_failure_leaves_an_operating_monitor_without_hidden_mode() -> Result<()> {
    let (_root, background, _) = start_fixture(|callbacks| {
        callbacks.capabilities.send_replace(Capabilities {
            status_icon: Availability::Starting,
            ..Default::default()
        });
        anyhow::bail!("fixture startup failed")
    })?;
    let view = background.view.borrow();
    assert_eq!(view.capabilities.status_icon, Availability::Unavailable);
    assert!(!view.capabilities.can_start_hidden());
    assert!(view.status.contains("fixture startup failed"));
    Ok(())
}

#[compio::test]
async fn settings_persist_without_unsupported_login_toggle_and_summary_opens_settings() -> Result<()>
{
    let (callbacks, received) = std::sync::mpsc::sync_channel(1);
    let (root, background, signal) = start_fixture(move |native| {
        native.capabilities.send_replace(Capabilities {
            notifications: Availability::Ready,
            activation: Availability::Ready,
            login_startup: Availability::Unavailable,
            ..Default::default()
        });
        callbacks.send(native.clone()).unwrap();
        Ok(FakeNative { _callbacks: native })
    })?;
    let callbacks = received.try_recv()?;
    let mut view = background.view.clone();
    background.test_notification();
    timeout(
        Duration::from_secs(3),
        view.wait_for(|state| state.status.contains("fixture notification rejected")),
    )
    .await??;

    let notice = test_notice(Uuid::new_v4(), true);
    let key = notice.key.clone();
    callbacks.event(Event::Activate(notice))?;
    timeout(
        Duration::from_secs(3),
        view.wait_for(|state| state.selected.as_ref().is_some_and(|item| item.key == key)),
    )
    .await??;

    background.configure(Settings {
        start_at_login: true,
        enabled: false,
        ..Default::default()
    });
    let updated = timeout(
        Duration::from_secs(3),
        view.wait_for(|state| !state.settings.enabled),
    )
    .await??;
    assert!(!updated.settings.start_at_login);
    drop(updated);
    assert_eq!(
        signal.take_presentation(),
        Some(crate::app::signal::Presentation::Open)
    );
    let file = std::fs::read(root.path().join("data/agent-deck/notifications.json"))?;
    let saved = serde_json::from_slice::<Ledger>(&file)?;
    assert!(!saved.settings.enabled);
    assert!(!saved.settings.start_at_login);

    drop(background);
    assert_eq!(
        callbacks.event(Event::TogglePause),
        Err(NativeError::Disconnected)
    );
    Ok(())
}

struct TestExtensionServer {
    dir: PathBuf,
    handle: corvid_extension_host::ExtensionServerHandle,
    events: async_channel::Receiver<ExtensionHostEvent>,
    stop: async_channel::Sender<()>,
    thread: std::thread::JoinHandle<Result<()>>,
}

fn spawn_extension_server(dir: &tempfile::TempDir) -> Result<TestExtensionServer> {
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    fs::create_dir_all(plugins_dir.join("agent-deck"))?;
    fs::write(
        plugins_dir.join("agent-deck/plugin.json"),
        include_str!("../../../plugin.json"),
    )?;
    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, ext_handle, ext_events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4())?;
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx
        .recv_blocking()
        .context("waiting for test ExtensionServer")?;
    Ok(TestExtensionServer {
        dir: ext_dir,
        handle: ext_handle,
        events: ext_events,
        stop: ext_stop_tx,
        thread: ext_thread,
    })
}

#[compio::test]
async fn notification_clicks_route_through_extension_host_and_record_disconnected_error()
-> Result<()> {
    #[cfg(not(windows))]
    let ext_root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    #[cfg(windows)]
    let ext_root = tempfile::tempdir()?;
    let TestExtensionServer {
        dir: ext_dir,
        handle: ext_handle,
        events: ext_events,
        stop: ext_stop_tx,
        thread: ext_thread,
    } = spawn_extension_server(&ext_root)?;

    let signal = UiSignal::default();
    let (bridge, _snapshots) = AiAgentsBridge::connect_sdk(ext_dir, signal.clone());
    timeout(COMMAND_TIMEOUT, async {
        loop {
            if let Ok(ExtensionHostEvent::PluginConnected { ref plugin_id, .. }) =
                ext_events.try_recv()
                && plugin_id == "corvid.agent-deck"
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    let (callbacks, native) = std::sync::mpsc::sync_channel(1);
    let (data_root, background, signal) = start_fixture_with_bridge(bridge, signal, move |cb| {
        callbacks.send(cb.clone())?;
        Ok(FakeNative { _callbacks: cb })
    })?;
    let callbacks = native.try_recv()?;

    let mut notice = test_notice(Uuid::new_v4(), true);
    notice.summary = false;
    callbacks.event(Event::Activate(notice.clone()))?;

    let mut observed = false;
    timeout(COMMAND_TIMEOUT, async {
        while let Ok(event) = ext_events.recv().await {
            if let ExtensionHostEvent::FocusRequested {
                plugin_id,
                host_id,
                remote_epoch,
                agent_run_id,
                pane_id,
                peer_pid: _,
            } = event
            {
                assert_eq!(plugin_id, "corvid.agent-deck");
                assert_eq!(host_id, notice.key.host);
                assert_eq!(remote_epoch, notice.key.epoch);
                assert_eq!(agent_run_id, Some(notice.key.run));
                assert_eq!(pane_id, None);
                observed = true;
                break;
            }
        }
    })
    .await?;
    anyhow::ensure!(
        observed,
        "ExtensionHost did not receive notification FocusRequested"
    );

    // Retire the plugin session so the next activation records the disconnected error.
    ext_handle.retire_plugin("corvid.agent-deck", None)?;
    timeout(COMMAND_TIMEOUT, async {
        while !signal.quitting() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    let mut failed_notice = test_notice(Uuid::new_v4(), true);
    failed_notice.summary = false;
    callbacks.event(Event::Activate(failed_notice.clone()))?;
    let mut view = background.view.clone();
    timeout(
        COMMAND_TIMEOUT,
        view.wait_for(|state| {
            state.history.iter().any(|entry| {
                entry.key == failed_notice.key
                    && entry
                        .focus_error
                        .as_deref()
                        .is_some_and(|error| !error.is_empty())
            })
        }),
    )
    .await
    .context("recording notification focus failure")??;

    let saved = std::fs::read(data_root.path().join("data/agent-deck/notifications.json"))?;
    let ledger: Ledger = serde_json::from_slice(&saved)?;
    ledger.validate()?;
    assert_eq!(ledger.history.len(), 1);
    assert_eq!(ledger.history[0].key, failed_notice.key);
    assert_eq!(signal.take_presentation(), None);

    drop(background);
    drop(ext_stop_tx);
    let _ = ext_thread.join();
    Ok(())
}

#[test]
fn saturated_callback_queue_reports_loss_and_closure() -> Result<()> {
    let (events, mut rx) = mpsc::channel(1);
    let (issues, observed) = watch::channel(None);
    let callbacks = Callbacks {
        events,
        issues,
        capabilities: watch::channel(Capabilities::default()).0,
        signal: UiSignal::default(),
    };
    callbacks.event(Event::OpenNotifications)?;
    assert_eq!(
        callbacks.event(Event::TogglePause),
        Err(NativeError::QueueFull)
    );
    assert_eq!(*observed.borrow(), Some(NativeError::QueueFull));
    assert!(matches!(rx.try_recv()?, Event::OpenNotifications));
    drop(rx);
    assert_eq!(
        callbacks.event(Event::TogglePause),
        Err(NativeError::Disconnected)
    );
    Ok(())
}
