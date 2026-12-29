#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use async_process::{Child, Command};
use corvid_agent_deck_ui::deck_core::layout::{BAR_HEIGHT, GAP, KEY_HEIGHT, KEY_WIDTH};
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{AgentBadge, AgentKey};
use corvid_ai_agents::intelligence::{
    AgentSnapshot, NormalizedAgent, NormalizedAvailability, ResolveProviderRequest,
    ResolvedProviderMetadata, TOPIC_AGENTS_UPDATED,
};
use corvid_async::time::{sleep, timeout};
use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, ExtensionServerHandle, discover_in_dirs,
};
use corvid_plugin_sdk::{HostClient, HostConnection, HostEvent, HostInfo};
use image::GenericImageView;
use uuid::Uuid;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

fn deck_binary() -> PathBuf {
    std::env::var_os("CORVID_UI_DECK_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_corvid-agent-deck")))
}

struct ExpectedFocus {
    host_id: Uuid,
    epoch: Uuid,
    run_id: Uuid,
    pane_id: Uuid,
}

#[allow(clippy::too_many_arguments)]
fn fixture_agent(
    host_id: Uuid,
    epoch: Uuid,
    terminal_id: Uuid,
    pane_id: Uuid,
    provider_id: &str,
    display_name: &str,
    badge: AgentBadge,
    pending_requests: u32,
    unverified_requests: u32,
    title: &str,
) -> NormalizedAgent {
    NormalizedAgent {
        key: AgentKey {
            host_id,
            epoch,
            terminal_id,
        },
        terminal_id,
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        pane_id,
        provider_id: provider_id.into(),
        provider_display_name: display_name.into(),
        icon_hint: None,
        accent_color: None,
        availability: NormalizedAvailability::Available,
        badge,
        pending_requests,
        unverified_requests,
        unseen_attention: 0,
        latest_unseen_attention_id: None,
        terminal_available: true,
        session_title: Some(title.into()),
        last_observed_unix_ms: Some(1_000),
        pending_since_unix_ms: None,
        response_observed_unix_ms: None,
        program_resume: None,
        pinned: false,
        priority_score: 50.0,
    }
}

struct MockExtensionHarness {
    ext_dir: PathBuf,
    data_dir: PathBuf,
    ext_handle: ExtensionServerHandle,
    ext_events: async_channel::Receiver<ExtensionHostEvent>,
    ext_stop: async_channel::Sender<()>,
    ext_thread: Option<std::thread::JoinHandle<Result<()>>>,
    ai_client: HostClient,
    snapshot: Arc<Mutex<AgentSnapshot>>,
    synced_rx: corvid_async::watch::Receiver<bool>,
    ai_thread: Option<std::thread::JoinHandle<()>>,
}

impl MockExtensionHarness {
    fn start(root: &Path, initial: AgentSnapshot) -> Result<Self> {
        let ext_dir = root.join("ext");
        let data_dir = root.join("data");
        let plugins_dir = root.join("plugins");
        std::fs::create_dir_all(&data_dir)?;
        std::fs::create_dir_all(plugins_dir.join("agent-deck"))?;
        std::fs::create_dir_all(plugins_dir.join("ai-agents"))?;
        std::fs::write(
            plugins_dir.join("agent-deck/plugin.json"),
            include_str!("../../../plugin.json"),
        )?;
        std::fs::write(
            plugins_dir.join("ai-agents/plugin.json"),
            include_str!("../../../../ai-agents/plugin.json"),
        )?;

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4())?;
        let (ext_stop, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx
            .recv_blocking()
            .context("ExtensionServer failed to become ready")?;

        let (ai_client, ai_events) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            corvid_ai_agents::REQUIRED_PERMISSIONS,
        )?;
        ai_client.register_services(&[AI_AGENTS_SERVICE_ID])?;

        let snapshot = Arc::new(Mutex::new(initial));
        let worker_snapshot = Arc::clone(&snapshot);
        let worker_client = ai_client.clone();
        let (synced_tx, synced_rx) = corvid_async::watch::channel(false);
        let ai_thread = std::thread::spawn(move || {
            while let Some(event) = ai_events.next() {
                match event {
                    HostEvent::ServiceCall(call) => match call.method.as_str() {
                        "get_snapshot" => {
                            let bytes = serde_json::to_vec(&*worker_snapshot.lock().unwrap())
                                .expect("serialize snapshot");
                            let _ = worker_client.respond_service_call(&call.call_id, &bytes);
                            let _ = synced_tx.send(true);
                        }
                        "resolve_provider" => {
                            let req: ResolveProviderRequest =
                                serde_json::from_slice(&call.payload_json)
                                    .unwrap_or(ResolveProviderRequest { provider_id: None });
                            let id = req.provider_id.unwrap_or_else(|| "terminal".into());
                            let display_name = match id.as_str() {
                                "codex" => "Codex",
                                "claude" => "Claude",
                                _ => "Terminal",
                            }
                            .to_owned();
                            let reply = ResolvedProviderMetadata {
                                provider_id: id,
                                display_name,
                                known: true,
                                icon_hint: None,
                                accent_color: None,
                                resumable: false,
                            };
                            let bytes = serde_json::to_vec(&reply).expect("serialize provider");
                            let _ = worker_client.respond_service_call(&call.call_id, &bytes);
                        }
                        other => {
                            let _ = worker_client.respond_service_error(
                                &call.call_id,
                                "MethodNotFound",
                                &format!("unsupported mock method '{other}'"),
                            );
                        }
                    },
                    HostEvent::Retire => break,
                    _ => {}
                }
            }
        });

        Ok(Self {
            ext_dir,
            data_dir,
            ext_handle,
            ext_events,
            ext_stop,
            ext_thread: Some(ext_thread),
            ai_client,
            snapshot,
            synced_rx,
            ai_thread: Some(ai_thread),
        })
    }

    fn publish(&self, next: AgentSnapshot) -> Result<()> {
        *self.snapshot.lock().unwrap() = next.clone();
        self.ai_client.publish_service_event_json(
            AI_AGENTS_SERVICE_ID,
            TOPIC_AGENTS_UPDATED,
            &next,
        )?;
        Ok(())
    }

    async fn wait_for_deck_connected(&self) -> Result<()> {
        timeout(COMMAND_TIMEOUT, async {
            loop {
                if self.ext_handle.is_connected("corvid.agent-deck") {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }
}

impl Drop for MockExtensionHarness {
    fn drop(&mut self) {
        let _ = self.ext_handle.retire_plugin("corvid.ai-agents");
        if let Some(thread) = self.ai_thread.take() {
            let _ = thread.join();
        }
        let _ = self.ext_stop.try_send(());
        if let Some(thread) = self.ext_thread.take() {
            let _ = thread.join();
        }
    }
}

#[compio::test]
async fn grid_routes_clicks_to_local_and_two_ssh_scopes_including_a_late_host() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    // Sharing an agent run ID deliberately rules out lookup by a label or an unqualified run.
    let common_run = Uuid::new_v4();
    let local = ExpectedFocus {
        host_id: Uuid::from_u128(1),
        epoch: Uuid::new_v4(),
        run_id: common_run,
        pane_id: Uuid::from_u128(101),
    };
    let first = ExpectedFocus {
        host_id: Uuid::from_u128(2),
        epoch: Uuid::new_v4(),
        run_id: common_run,
        pane_id: Uuid::from_u128(102),
    };
    let second = ExpectedFocus {
        host_id: Uuid::from_u128(3),
        epoch: Uuid::new_v4(),
        run_id: common_run,
        pane_id: Uuid::from_u128(103),
    };

    let initial = AgentSnapshot {
        hosts: vec![
            HostInfo {
                host_id: local.host_id,
                label: "Local".into(),
                epoch: Some(local.epoch),
                sequence: 1,
                connection: HostConnection::Ready,
            },
            HostInfo {
                host_id: first.host_id,
                label: "SSH · first".into(),
                epoch: Some(first.epoch),
                sequence: 1,
                connection: HostConnection::Ready,
            },
        ],
        agents: vec![
            fixture_agent(
                local.host_id,
                local.epoch,
                local.run_id,
                local.pane_id,
                "codex",
                "Codex",
                AgentBadge::Working,
                1,
                0,
                "Model request",
            ),
            fixture_agent(
                first.host_id,
                first.epoch,
                first.run_id,
                first.pane_id,
                "claude",
                "Claude",
                AgentBadge::Ready,
                0,
                1,
                "Tool execution",
            ),
        ],
        attention: Vec::new(),
        generated_unix_ms: 1_000,
    };

    let mut harness = MockExtensionHarness::start(root.path(), initial.clone())?;
    let _manager = Command::new("openbox")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let mut deck = Command::new(deck_binary())
        .env("CORVID_EXTENSION_RUNTIME_DIR", &harness.ext_dir)
        .env("CORVID_PLUGIN_DATA_DIR", &harness.data_dir)
        .kill_on_drop(true)
        .spawn()?;
    let window = window_id(&mut deck).await?;
    harness.wait_for_deck_connected().await?;

    // Reopening via ExtensionHost surface action reuses the single visible window.
    ensure!(
        harness
            .ext_handle
            .invoke_or_queue_action("corvid.agent-deck", "open_surface".into())?,
        "open_surface was not delivered to connected Agent Deck"
    );
    let visible_deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        let visible = Command::new("xdotool")
            .args(["search", "--onlyvisible", "--name", "^Corvid Agent Deck$"])
            .output()
            .await?;
        let windows = String::from_utf8(visible.stdout)?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if windows == [window.as_str()] {
            break;
        }
        ensure!(
            Instant::now() < visible_deadline,
            "timed out waiting for single Corvid Agent Deck window {window:?}; last={windows:?}"
        );
        sleep(Duration::from_millis(50)).await;
    }

    click_card(&window, 0, &local, &mut harness.ext_events).await?;
    click_card(&window, 1, &first, &mut harness.ext_events).await?;

    let mut expanded = initial;
    expanded.hosts.push(HostInfo {
        host_id: second.host_id,
        label: "SSH · late".into(),
        epoch: Some(second.epoch),
        sequence: 1,
        connection: HostConnection::Ready,
    });
    expanded.agents.push(fixture_agent(
        second.host_id,
        second.epoch,
        second.run_id,
        second.pane_id,
        "claude",
        "Claude",
        AgentBadge::ResponseObserved,
        0,
        0,
        "Response observed",
    ));
    expanded.generated_unix_ms = 2_000;
    harness.publish(expanded)?;

    click_card(&window, 2, &second, &mut harness.ext_events).await?;
    if let Some(path) = std::env::var_os("CORVID_MULTI_HOST_GRID_SCREENSHOT") {
        capture_focused(Path::new(&path)).await?;
    }
    deck.kill()?;
    println!(
        "PASS: Local and two SSH cards routed exact host, epoch, run, and pane IDs via ExtensionHost"
    );
    Ok(())
}

#[compio::test]
async fn card_titles_animate_only_when_overflowing_the_card() -> Result<()> {
    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    let host_id = Uuid::from_u128(1);
    let epoch = Uuid::new_v4();
    let initial = AgentSnapshot {
        hosts: vec![HostInfo {
            host_id,
            label: "Local".into(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }],
        agents: vec![
            fixture_agent(
                host_id,
                epoch,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "claude",
                "Claude",
                AgentBadge::Ready,
                0,
                0,
                "Short",
            ),
            fixture_agent(
                host_id,
                epoch,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "codex",
                "Codex",
                AgentBadge::Working,
                0,
                0,
                "Investigate very long agent thread title marquee scrolling",
            ),
        ],
        attention: Vec::new(),
        generated_unix_ms: 1_000,
    };

    let mut harness = MockExtensionHarness::start(root.path(), initial)?;
    let mut manager = Command::new("openbox")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut deck = Command::new(deck_binary())
        .env("CORVID_EXTENSION_RUNTIME_DIR", &harness.ext_dir)
        .env("CORVID_PLUGIN_DATA_DIR", &harness.data_dir)
        .kill_on_drop(true)
        .spawn()?;
    let _window = window_id(&mut deck).await?;
    timeout(COMMAND_TIMEOUT, async {
        while !*harness.synced_rx.borrow_and_update() {
            ensure!(
                harness.synced_rx.changed().await.is_ok(),
                "fixture stopped before initial sync"
            );
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("waiting for initial Agent Deck run sync")??;

    // Wait for the initial card paint to settle before capturing frame1.
    let frame1_path = root.path().join("frame1.png");
    let frame1 = timeout(COMMAND_TIMEOUT, async {
        let mut prev: Option<image::DynamicImage> = None;
        loop {
            capture_focused(&frame1_path).await?;
            let candidate = image::open(&frame1_path)?;
            let (w, h) = candidate.dimensions();
            let band = card_title_band(0, w, h);
            let painted = band_has_multiple_colors(&candidate, band);
            let settled = prev.as_ref().is_some_and(|previous| {
                previous.dimensions() == (w, h) && diff_pixels(previous, &candidate, band) == 0
            });
            if painted && settled {
                return Ok::<image::DynamicImage, anyhow::Error>(candidate);
            }
            prev = Some(candidate);
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("waiting for initial Agent Deck card paint to settle")??;
    sleep(Duration::from_millis(1800)).await;
    let frame2_path = root.path().join("frame2.png");
    capture_focused(&frame2_path).await?;

    if let Some(preview_dir) = std::env::var_os("CORVID_DECK_MARQUEE_PREVIEW_DIR") {
        let dir = PathBuf::from(preview_dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::copy(&frame1_path, dir.join("deck-marquee-frame1.png"))?;
        std::fs::copy(&frame2_path, dir.join("deck-marquee-frame2.png"))?;
    }

    let frame2 = image::open(&frame2_path)?;
    ensure!(
        frame1.dimensions() == frame2.dimensions(),
        "focused window dimensions changed between marquee frames"
    );

    let (width, height) = frame1.dimensions();
    let short_diff = diff_pixels(&frame1, &frame2, card_title_band(0, width, height));
    let long_diff = diff_pixels(&frame1, &frame2, card_title_band(1, width, height));
    deck.kill()?;
    let _ = deck.status().await;
    let _ = manager.kill();
    let _ = manager.status().await;
    timeout(Duration::from_secs(5), async {
        loop {
            let shown = Command::new("xdotool")
                .args(["search", "--onlyvisible", "--name", "^Corvid Agent Deck$"])
                .output()
                .await?;
            if String::from_utf8(shown.stdout)?.lines().next().is_none() {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("waiting for first Deck window to close")??;

    ensure!(
        short_diff == 0,
        "expected short non-overflowing card title to stay static, observed {short_diff} differing pixels"
    );
    ensure!(
        long_diff > 0,
        "expected overflowing card title to animate horizontally, observed 0 differing pixels"
    );
    println!("PASS: short card diff={short_diff}, long marquee card diff={long_diff}");
    Ok(())
}

fn card_title_band(index: u32, image_width: u32, image_height: u32) -> (u32, u32, u32, u32) {
    let card_w = KEY_WIDTH as u32;
    let card_h = KEY_HEIGHT as u32;
    let gap = GAP as u32;
    let x0 = 12 + index * (card_w + gap) + 4;
    let x1 = (x0 + card_w - 8).min(image_width);
    // Anchor from the bottom of the client area: footer + grid py(8) + row 1 + gap + row 0.
    let row0_bottom = image_height.saturating_sub(BAR_HEIGHT as u32 + 8 + card_h + gap);
    let y0 = row0_bottom.saturating_sub(34);
    let y1 = row0_bottom.saturating_sub(4).min(image_height);
    (x0, y0, x1, y1)
}

fn band_has_multiple_colors(
    image: &image::DynamicImage,
    (x0, y0, x1, y1): (u32, u32, u32, u32),
) -> bool {
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    let first = image.get_pixel(x0, y0);
    for y in y0..y1 {
        for x in x0..x1 {
            if image.get_pixel(x, y) != first {
                return true;
            }
        }
    }
    false
}

fn diff_pixels(
    a: &image::DynamicImage,
    b: &image::DynamicImage,
    (x0, y0, x1, y1): (u32, u32, u32, u32),
) -> usize {
    let mut changed = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if a.get_pixel(x, y) != b.get_pixel(x, y) {
                changed += 1;
            }
        }
    }
    changed
}

async fn capture_focused(path: &Path) -> Result<()> {
    let status = Command::new("scrot")
        .args(["--overwrite", "--focused"])
        .arg(path)
        .status()
        .await?;
    ensure!(status.success(), "capturing focused Deck window");
    Ok(())
}

async fn window_id(deck: &mut Child) -> Result<String> {
    timeout(Duration::from_secs(10), async {
        loop {
            ensure!(deck.try_status()?.is_none(), "Deck stopped during startup");
            let shown = Command::new("xdotool")
                .args(["search", "--onlyvisible", "--name", "^Corvid Agent Deck$"])
                .output()
                .await?;
            if shown.status.success()
                && let Some(id) = String::from_utf8(shown.stdout)?.lines().next()
            {
                let activate = Command::new("xdotool")
                    .args(["windowactivate", id])
                    .status()
                    .await?;
                if activate.success() {
                    let active = Command::new("xdotool")
                        .arg("getactivewindow")
                        .output()
                        .await?;
                    let focused = Command::new("xdotool")
                        .arg("getwindowfocus")
                        .output()
                        .await?;
                    if active.status.success()
                        && focused.status.success()
                        && String::from_utf8_lossy(&active.stdout).trim() == id
                        && String::from_utf8_lossy(&focused.stdout).trim() == id
                    {
                        return Ok(id.to_owned());
                    }
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("opening the Agent Deck window")?
}

async fn click_card(
    window: &str,
    index: u32,
    expected: &ExpectedFocus,
    ext_events: &mut async_channel::Receiver<ExtensionHostEvent>,
) -> Result<()> {
    let x = (55 + index * 94).to_string();
    timeout(Duration::from_secs(12), async {
        loop {
            let status = Command::new("xdotool")
                .args(["mousemove", "--window", window, &x, "85", "click", "1"])
                .status()
                .await?;
            ensure!(status.success(), "clicking the Deck card");
            let deadline = Instant::now() + Duration::from_millis(350);
            while Instant::now() < deadline {
                if let Ok(event) = ext_events.try_recv() {
                    if let ExtensionHostEvent::FocusRequested {
                        plugin_id,
                        host_id,
                        remote_epoch,
                        terminal_id,
                        pane_id,
                        peer_pid: _,
                    } = event
                    {
                        ensure!(plugin_id == "corvid.agent-deck");
                        ensure!(host_id == expected.host_id);
                        ensure!(remote_epoch == expected.epoch);
                        ensure!(terminal_id == Some(expected.run_id));
                        ensure!(pane_id == Some(expected.pane_id));
                        return Ok(());
                    }
                    continue;
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    })
    .await
    .with_context(|| format!("routing card {index} to {}", expected.host_id))?
}
