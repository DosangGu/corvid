#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use corvid_agent_deck_ui::deck_core::layout::{BAR_HEIGHT, GAP, KEY_HEIGHT, KEY_WIDTH};
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, NormalizedAgent, NormalizedAvailability,
    ResolveProviderRequest, ResolvedProviderMetadata, TOPIC_AGENTS_UPDATED,
};
use corvid_async::time::{sleep, timeout};
use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, ExtensionServerHandle, discover_in_dirs,
};
use corvid_plugin_sdk::{HostClient, HostConnection, HostEvent, HostInfo};
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use uuid::Uuid;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, HDC, SelectObject,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClientRect, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    PostMessageW, SetCursorPos, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
};

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, flags: u32) -> i32;
}

fn deck_binary() -> PathBuf {
    std::env::var_os("CORVID_UI_DECK_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_corvid-agent-deck")))
}

struct DeckProcess {
    child: Child,
}

impl Drop for DeckProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
    let root = tempfile::tempdir()?;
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
    let mut deck = DeckProcess {
        child: Command::new(deck_binary())
            .env("CORVID_EXTENSION_RUNTIME_DIR", &harness.ext_dir)
            .env("CORVID_PLUGIN_DATA_DIR", &harness.data_dir)
            .spawn()?,
    };
    let window = wait_for_deck_window(&mut deck.child).await?;
    harness.wait_for_deck_connected().await?;

    // Reopening via ExtensionHost surface action reuses the single visible window.
    ensure!(
        harness
            .ext_handle
            .invoke_or_queue_action("corvid.agent-deck", "open_surface".into())?,
        "open_surface was not delivered to connected Agent Deck"
    );
    sleep(Duration::from_millis(150)).await;
    assert_eq!(visible_deck_windows(deck.child.id()), vec![window]);

    click_card(window, 0, &local, &mut harness.ext_events).await?;
    click_card(window, 1, &first, &mut harness.ext_events).await?;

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

    click_card(window, 2, &second, &mut harness.ext_events).await?;
    println!(
        "PASS: Local and two SSH cards routed exact host, epoch, run, and pane IDs via ExtensionHost"
    );
    Ok(())
}

#[compio::test]
async fn card_titles_animate_only_when_overflowing_the_card() -> Result<()> {
    let root = tempfile::tempdir()?;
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
    let mut deck = DeckProcess {
        child: Command::new(deck_binary())
            .env("CORVID_EXTENSION_RUNTIME_DIR", &harness.ext_dir)
            .env("CORVID_PLUGIN_DATA_DIR", &harness.data_dir)
            .spawn()?,
    };
    let window = wait_for_deck_window(&mut deck.child).await?;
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

    let scale = dpi_scale(window);
    let frame1 = timeout(COMMAND_TIMEOUT, async {
        let mut prev: Option<DynamicImage> = None;
        loop {
            let candidate = capture_client(window)?;
            let (w, h) = candidate.dimensions();
            let band = card_title_band(0, w, h, scale);
            let painted = band_has_multiple_colors(&candidate, band);
            let settled = prev.as_ref().is_some_and(|previous| {
                previous.dimensions() == (w, h) && diff_pixels(previous, &candidate, band) == 0
            });
            if painted && settled {
                return Ok::<DynamicImage, anyhow::Error>(candidate);
            }
            prev = Some(candidate);
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("waiting for initial Agent Deck card paint to settle")??;

    sleep(Duration::from_millis(1800)).await;
    let frame2 = capture_client(window)?;
    ensure!(
        frame1.dimensions() == frame2.dimensions(),
        "focused window dimensions changed between marquee frames"
    );

    let (width, height) = frame1.dimensions();
    let short_diff = diff_pixels(&frame1, &frame2, card_title_band(0, width, height, scale));
    let long_diff = diff_pixels(&frame1, &frame2, card_title_band(1, width, height, scale));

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

#[compio::test]
async fn hover_tooltip_dismisses_when_pointer_leaves_deck_window() -> Result<()> {
    let root = tempfile::tempdir()?;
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
                AgentBadge::Working,
                0,
                0,
                "Alpha",
            ),
            fixture_agent(
                host_id,
                epoch,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "codex",
                "Codex",
                AgentBadge::Ready,
                0,
                0,
                "Beta",
            ),
        ],
        attention: Vec::new(),
        generated_unix_ms: 1_000,
    };

    let mut harness = MockExtensionHarness::start(root.path(), initial)?;
    let mut deck = DeckProcess {
        child: Command::new(deck_binary())
            .env("CORVID_EXTENSION_RUNTIME_DIR", &harness.ext_dir)
            .env("CORVID_PLUGIN_DATA_DIR", &harness.data_dir)
            .spawn()?,
    };
    let window = wait_for_deck_window(&mut deck.child).await?;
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

    let outside = outside_point(window)?;
    move_cursor(outside.x, outside.y)?;
    let scale = dpi_scale(window);
    let baseline = timeout(COMMAND_TIMEOUT, async {
        let mut prev: Option<DynamicImage> = None;
        loop {
            let candidate = capture_client(window)?;
            let (w, h) = candidate.dimensions();
            let full = (0, 0, w, h);
            let painted = band_has_multiple_colors(&candidate, card_title_band(0, w, h, scale));
            let settled = prev.as_ref().is_some_and(|previous| {
                previous.dimensions() == (w, h) && diff_pixels(previous, &candidate, full) == 0
            });
            if painted && settled {
                return Ok::<DynamicImage, anyhow::Error>(candidate);
            }
            prev = Some(candidate);
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("waiting for initial Agent Deck baseline paint to settle")??;
    let (width, height) = baseline.dimensions();
    let full = (0, 0, width, height);

    // 1. Open tooltip on Card 0, then teleport cursor outside the Deck window.
    let card0 = client_to_screen(window, 55.0 * scale, 85.0 * scale)?;
    move_cursor(card0.x, card0.y)?;
    move_cursor(card0.x + 1, card0.y)?;
    let tooltip_probe = scaled_region(100.0, 88.0, 180.0, 160.0, scale, width, height);
    timeout(Duration::from_secs(5), async {
        loop {
            let current = capture_client(window)?;
            if diff_pixels(&baseline, &current, tooltip_probe) > 0 {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("waiting for Card 0 hover tooltip to appear")??;

    move_cursor(outside.x, outside.y)?;
    timeout(Duration::from_secs(3), async {
        loop {
            let current = capture_client(window)?;
            if current.dimensions() == baseline.dimensions()
                && diff_pixels(&baseline, &current, full) == 0
            {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("waiting for visible tooltip to dismiss after cursor left Deck window")??;

    // 2. Hover unselected Card 1 briefly, then leave before the 500ms tooltip delay expires.
    let card1 = client_to_screen(window, 149.0 * scale, 85.0 * scale)?;
    let card1_band = scaled_region(106.0, 44.0, 192.0, 124.0, scale, width, height);
    move_cursor(card1.x, card1.y)?;
    timeout(Duration::from_millis(400), async {
        loop {
            let current = capture_client(window)?;
            if diff_pixels(&baseline, &current, card1_band) > 0 {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for Card 1 hover border after pointer entry")??;

    move_cursor(outside.x, outside.y)?;
    sleep(Duration::from_millis(800)).await;
    let after_leave = capture_client(window)?;
    ensure!(
        after_leave.dimensions() == baseline.dimensions(),
        "Deck window dimensions changed during hover leave check"
    );
    let stuck_diff = diff_pixels(&baseline, &after_leave, full);
    ensure!(
        stuck_diff == 0,
        "expected pending tooltip and hover border to stay cleared after leaving Deck, observed {stuck_diff} differing pixels"
    );

    println!("PASS: hover tooltip dismissed and pending show timer cancelled on window leave");
    Ok(())
}

fn client_to_screen(window: HWND, x: f32, y: f32) -> Result<POINT> {
    let mut point = POINT {
        x: x.round() as i32,
        y: y.round() as i32,
    };
    ensure!(
        unsafe { ClientToScreen(window, &mut point) } != 0,
        "mapping Deck client coordinate to screen"
    );
    Ok(point)
}

fn outside_point(window: HWND) -> Result<POINT> {
    let mut rect = RECT::default();
    ensure!(
        unsafe { GetWindowRect(window, &mut rect) } != 0,
        "reading Deck window bounds for outside cursor position"
    );
    let x = if rect.left >= 40 {
        rect.left - 30
    } else {
        rect.right + 30
    };
    let y = if rect.top >= 40 {
        rect.top - 30
    } else {
        rect.bottom + 30
    };
    Ok(POINT { x, y })
}

fn move_cursor(x: i32, y: i32) -> Result<()> {
    ensure!(
        unsafe { SetCursorPos(x, y) } != 0,
        "moving OS cursor to ({x}, {y})"
    );
    Ok(())
}

fn scaled_region(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    scale: f32,
    width: u32,
    height: u32,
) -> (u32, u32, u32, u32) {
    let px = |logical: f32| (logical * scale).round() as u32;
    (
        px(x0).min(width),
        px(y0).min(height),
        px(x1).min(width),
        px(y1).min(height),
    )
}

fn dpi_scale(window: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(window) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

fn card_title_band(
    index: u32,
    image_width: u32,
    image_height: u32,
    scale: f32,
) -> (u32, u32, u32, u32) {
    let px = |logical: f32| (logical * scale).round() as u32;
    let card_w = px(KEY_WIDTH);
    let card_h = px(KEY_HEIGHT);
    let gap = px(GAP);
    let x0 = px(12.0) + index * (card_w + gap) + px(4.0);
    let x1 = (x0 + card_w.saturating_sub(px(8.0))).min(image_width);
    let row0_bottom = image_height.saturating_sub(px(BAR_HEIGHT) + px(8.0) + card_h + gap);
    let y0 = row0_bottom.saturating_sub(px(34.0));
    let y1 = row0_bottom.saturating_sub(px(4.0)).min(image_height);
    (x0, y0, x1, y1)
}

fn band_has_multiple_colors(image: &DynamicImage, (x0, y0, x1, y1): (u32, u32, u32, u32)) -> bool {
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
    a: &DynamicImage,
    b: &DynamicImage,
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

fn capture_client(window: HWND) -> Result<DynamicImage> {
    let mut win_rect = RECT::default();
    let mut client_rect = RECT::default();
    ensure!(
        unsafe { GetWindowRect(window, &mut win_rect) } != 0
            && unsafe { GetClientRect(window, &mut client_rect) } != 0,
        "reading Deck bounds for capture"
    );
    let mut origin = POINT { x: 0, y: 0 };
    ensure!(
        unsafe { ClientToScreen(window, &mut origin) } != 0,
        "mapping Deck client origin"
    );

    let win_w = (win_rect.right - win_rect.left).max(1);
    let win_h = (win_rect.bottom - win_rect.top).max(1);
    let cli_w = (client_rect.right - client_rect.left).max(1);
    let cli_h = (client_rect.bottom - client_rect.top).max(1);
    let off_x = (origin.x - win_rect.left).clamp(0, win_w - cli_w);
    let off_y = (origin.y - win_rect.top).clamp(0, win_h - cli_h);

    let mem_dc = unsafe { CreateCompatibleDC(null_mut()) };
    ensure!(!mem_dc.is_null(), "CreateCompatibleDC failed");

    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: win_w,
            biHeight: -win_h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = null_mut();
    let bitmap =
        unsafe { CreateDIBSection(mem_dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if bitmap.is_null() || bits.is_null() {
        unsafe { DeleteDC(mem_dc) };
        anyhow::bail!("CreateDIBSection failed");
    }

    let previous = unsafe { SelectObject(mem_dc, bitmap) };
    let printed = unsafe { PrintWindow(window, mem_dc, 2) };
    unsafe { GdiFlush() };

    let result = if printed == 0 {
        Err(anyhow::anyhow!("PrintWindow failed"))
    } else {
        let len = (win_w as usize) * (win_h as usize) * 4;
        let raw = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), len) };
        let mut rgba = RgbaImage::new(cli_w as u32, cli_h as u32);
        for y in 0..cli_h {
            for x in 0..cli_w {
                let idx = (((off_y + y) * win_w + (off_x + x)) * 4) as usize;
                let bgra = &raw[idx..idx + 4];
                rgba.put_pixel(x as u32, y as u32, Rgba([bgra[2], bgra[1], bgra[0], 255]));
            }
        }
        Ok(DynamicImage::ImageRgba8(rgba))
    };

    unsafe {
        SelectObject(mem_dc, previous);
        DeleteObject(bitmap);
        DeleteDC(mem_dc);
    }
    result
}

fn visible_deck_windows(pid: u32) -> Vec<HWND> {
    let title: Vec<u16> = "Corvid Agent Deck".encode_utf16().chain(Some(0)).collect();
    let mut found = Vec::new();
    let mut window = null_mut();
    loop {
        window = unsafe { FindWindowExW(null_mut(), window, null(), title.as_ptr()) };
        if window.is_null() {
            break;
        }
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner == pid && unsafe { IsWindowVisible(window) } != 0 {
            found.push(window);
        }
    }
    found
}

async fn wait_for_deck_window(deck: &mut Child) -> Result<HWND> {
    timeout(Duration::from_secs(10), async {
        loop {
            ensure!(deck.try_wait()?.is_none(), "Deck stopped during startup");
            if let Some(window) = visible_deck_windows(deck.id()).into_iter().next() {
                return Ok(window);
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("opening the Agent Deck window")?
}

async fn click_card(
    window: HWND,
    index: u32,
    expected: &ExpectedFocus,
    ext_events: &mut async_channel::Receiver<ExtensionHostEvent>,
) -> Result<()> {
    let scale = dpi_scale(window);
    let x = ((55 + index * 94) as f32 * scale).round() as i32;
    let y = (85.0 * scale).round() as i32;
    let position = ((y << 16) | (x & 0xffff)) as isize;

    timeout(Duration::from_secs(12), async {
        loop {
            ensure!(
                unsafe { PostMessageW(window, WM_MOUSEMOVE, 0, position) } != 0
                    && unsafe { PostMessageW(window, WM_LBUTTONDOWN, 1, position) } != 0
                    && unsafe { PostMessageW(window, WM_LBUTTONUP, 0, position) } != 0,
                "posting click to Deck card"
            );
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
