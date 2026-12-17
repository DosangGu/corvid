#![cfg(windows)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::null;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, NormalizedAgent, NormalizedAvailability,
    TOPIC_AGENTS_UPDATED,
};
use corvid_extension_host::{ExtensionRegistry, ExtensionServer, discover_in_dirs};
use corvid_plugin_sdk::{HostClient, HostConnection, HostEvent, HostInfo};
use uuid::Uuid;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Programs, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Shell::NIN_SELECT;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[test]
fn tray_reopen_preserves_view_bounds_and_pin() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let ext_dir = directory.path().join("ext");
    let data_dir = directory.path().join("data");
    let plugins_dir = directory.path().join("plugins");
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
    let (ext_server, ext_handle, _ext_events) =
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
        .context("ExtensionServer failed to become ready")?;

    let (ai_client, ai_events) = HostClient::connect(
        &ext_dir,
        "corvid.ai-agents",
        env!("CARGO_PKG_VERSION"),
        corvid_ai_agents::REQUIRED_PERMISSIONS,
    )?;
    ai_client.register_services(&[AI_AGENTS_SERVICE_ID])?;
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(AgentSnapshot {
        hosts: Vec::new(),
        agents: Vec::new(),
        attention: Vec::new(),
        generated_unix_ms: 1_000,
    }));
    let worker_snapshot = std::sync::Arc::clone(&snapshot);
    let worker_client = ai_client.clone();
    let ai_thread = std::thread::spawn(move || {
        while let Some(event) = ai_events.next() {
            match event {
                HostEvent::ServiceCall(call) if call.method == "get_snapshot" => {
                    let bytes = serde_json::to_vec(&*worker_snapshot.lock().unwrap())
                        .expect("serialize snapshot");
                    let _ = worker_client.respond_service_call(&call.call_id, &bytes);
                }
                HostEvent::ServiceCall(call) => {
                    let _ = worker_client.respond_service_error(
                        &call.call_id,
                        "MethodNotFound",
                        "unsupported",
                    );
                }
                HostEvent::Retire => break,
                _ => {}
            }
        }
    });

    let shortcuts_before = agent_deck_shortcuts()?;
    let executable = std::env::var_os("CORVID_UI_DECK_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_corvid-agent-deck").into());
    let child = Command::new(executable)
        .env("CORVID_EXTENSION_RUNTIME_DIR", &ext_dir)
        .env("CORVID_PLUGIN_DATA_DIR", &data_dir)
        .spawn()?;
    let mut deck = DeckProcess { child };

    let tray = until("Deck tray window", || {
        find_window(deck.child.id(), Some("CorvidAgentDeckTray"), None)
    })
    .with_context(|| format!("Deck exit status: {:?}", deck.child.try_wait()))?;
    let window = until("visible Deck window", || {
        let window = find_window(deck.child.id(), None, Some("Corvid Agent Deck"))?;
        visible(window).then_some(window)
    })?;
    ensure!(
        agent_deck_shortcuts()? == shortcuts_before,
        "Desktop-hosted Agent Deck created unexpected Start Menu shortcuts"
    );

    let mini = window_state(window)?;
    assert!(!mini.resizable && !mini.pinned);
    let dpi = unsafe { GetDpiForWindow(window) } as f32;
    let expected_client = (
        (392.0 * dpi / 96.0).round() as i32,
        (256.0 * dpi / 96.0).round() as i32,
    );
    assert_eq!(client_size(window)?, expected_client);
    assert_eq!(top_edge_hit_test(window)?, HTCLIENT as isize);
    assert_eq!(
        unsafe { SendMessageW(window, WM_SYSCOMMAND, SC_SIZE as usize, 0) },
        0
    );
    assert_eq!(window_state(window)?, mini);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    ensure!(
        unsafe {
            GetMonitorInfoW(
                MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
                &mut info,
            )
        } != 0,
        "reading Deck monitor info"
    );
    let near_edge = RECT {
        left: info.rcWork.right - (mini.bounds[2] - mini.bounds[0]) - 4,
        top: info.rcWork.bottom - (mini.bounds[3] - mini.bounds[1]) - 4,
        right: info.rcWork.right - 4,
        bottom: info.rcWork.bottom - 4,
    };
    let mut snapped = near_edge;
    unsafe { SendMessageW(window, WM_MOVING, 0, &mut snapped as *mut RECT as LPARAM) };
    assert_ne!(
        (snapped.left, snapped.top),
        (near_edge.left, near_edge.top),
        "expected unpinned WM_MOVING near work-area corner to snap"
    );
    hide_and_reopen(window, tray, TrayEntry::Icon, mini)?;
    hide_and_reopen(window, tray, TrayEntry::Menu, mini)?;

    click_header(window, 53)?;
    let expanded_client = (
        (800.0 * dpi / 96.0).round() as i32,
        (560.0 * dpi / 96.0).round() as i32,
    );
    until("expanded resizable Deck", || {
        let state = window_state(window).ok()?;
        (state.resizable && client_size(window).ok() == Some(expanded_client)).then_some(state)
    })?;
    assert_eq!(top_edge_hit_test(window)?, HTTOP as isize);
    let expanded = window_state(window)?;
    let [left, top, right, bottom] = expanded.bounds;
    ensure!(
        unsafe {
            SetWindowPos(
                window,
                std::ptr::null_mut(),
                left - 35,
                top - 27,
                right - left - 60,
                bottom - top - 40,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        } != 0,
        "moving and resizing the expanded Deck"
    );
    let moved = window_state(window)?;
    assert_ne!(moved.bounds[0..2], expanded.bounds[0..2]);
    assert_eq!(moved.bounds[2] - moved.bounds[0], right - left - 60);
    assert_eq!(moved.bounds[3] - moved.bounds[1], bottom - top - 40);
    hide_and_reopen(window, tray, TrayEntry::Icon, moved)?;
    hide_and_reopen(window, tray, TrayEntry::Menu, moved)?;

    click_header(window, 87)?;
    let pinned = until("pinned expanded Deck", || {
        window_state(window)
            .ok()
            .filter(|state| state.pinned && !state.resizable)
    })?;
    assert_eq!(top_edge_hit_test(window)?, HTCLIENT as isize);
    assert_eq!(pinned.bounds, moved.bounds);
    assert_eq!(
        unsafe { SendMessageW(window, WM_SYSCOMMAND, SC_SIZE as usize, 0) },
        0
    );
    let mut pinned_move = near_edge;
    unsafe {
        SendMessageW(
            window,
            WM_MOVING,
            0,
            &mut pinned_move as *mut RECT as LPARAM,
        )
    };
    assert_eq!(
        (
            pinned_move.left,
            pinned_move.top,
            pinned_move.right,
            pinned_move.bottom
        ),
        (
            near_edge.left,
            near_edge.top,
            near_edge.right,
            near_edge.bottom
        ),
        "expected pinned WM_MOVING not to snap"
    );

    hide_and_reopen(window, tray, TrayEntry::Icon, pinned)?;
    hide_and_reopen(window, tray, TrayEntry::Menu, pinned)?;

    // Exercise status.attention NIM_MODIFY icon swaps through ai-agents events.
    let host_id = Uuid::from_u128(1);
    let epoch = Uuid::new_v4();
    let attention_snapshot = AgentSnapshot {
        hosts: vec![HostInfo {
            host_id,
            label: "Local".into(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }],
        agents: vec![NormalizedAgent {
            key: AgentKey {
                host_id,
                epoch,
                terminal_id: Uuid::new_v4(),
            },
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider_id: "claude".into(),
            provider_display_name: "Claude".into(),
            icon_hint: None,
            accent_color: None,
            availability: NormalizedAvailability::Available,
            badge: AgentBadge::NeedsInput,
            pending_requests: 1,
            unverified_requests: 0,
            unseen_attention: 1,
            latest_unseen_attention_id: None,
            terminal_available: true,
            session_title: Some("Attention check".into()),
            last_observed_unix_ms: Some(2_000),
            pending_since_unix_ms: Some(2_000),
            response_observed_unix_ms: None,
            program_resume: None,
            pinned: false,
            priority_score: 100.0,
        }],
        attention: Vec::new(),
        generated_unix_ms: 2_000,
    };
    *snapshot.lock().unwrap() = attention_snapshot.clone();
    ai_client.publish_service_event_json(
        AI_AGENTS_SERVICE_ID,
        TOPIC_AGENTS_UPDATED,
        &attention_snapshot,
    )?;
    sleep(Duration::from_millis(200));
    let idle_snapshot = AgentSnapshot {
        hosts: attention_snapshot.hosts,
        agents: Vec::new(),
        attention: Vec::new(),
        generated_unix_ms: 3_000,
    };
    *snapshot.lock().unwrap() = idle_snapshot.clone();
    ai_client.publish_service_event_json(
        AI_AGENTS_SERVICE_ID,
        TOPIC_AGENTS_UPDATED,
        &idle_snapshot,
    )?;
    sleep(Duration::from_millis(200));
    hide_and_reopen(window, tray, TrayEntry::Icon, pinned)?;

    post(tray, WM_COMMAND, 4, 0)?;
    let exit = until("Deck exit after choosing Quit", || {
        deck.child.try_wait().ok().flatten()
    })?;
    ensure!(exit.success(), "Deck exited with {exit}");
    ensure!(
        agent_deck_shortcuts()? == shortcuts_before,
        "Desktop-hosted Agent Deck left unexpected Start Menu shortcuts"
    );
    let _ = ext_handle.retire_plugin("corvid.ai-agents");
    let _ = ai_thread.join();
    drop(ext_stop_tx);
    let _ = ext_thread.join();
    Ok(())
}

fn agent_deck_shortcuts() -> Result<BTreeSet<PathBuf>> {
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None)? };
    let programs = unsafe { path.to_string() };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    let programs = PathBuf::from(programs?);
    let mut found = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(&programs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("Corvid Agent Deck") && n.ends_with(".lnk"))
            {
                found.insert(path);
            }
        }
    }
    Ok(found)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowState {
    bounds: [i32; 4],
    pinned: bool,
    resizable: bool,
}

fn window_state(window: HWND) -> Result<WindowState> {
    let mut rect = RECT::default();
    ensure!(
        unsafe { GetWindowRect(window, &mut rect) } != 0,
        "reading Deck frame"
    );
    let style = unsafe { GetWindowLongW(window, GWL_STYLE) } as u32;
    let extended = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    Ok(WindowState {
        bounds: [rect.left, rect.top, rect.right, rect.bottom],
        pinned: extended & WS_EX_TOPMOST != 0,
        resizable: style & WS_THICKFRAME != 0,
    })
}

fn client_size(window: HWND) -> Result<(i32, i32)> {
    let mut client = RECT::default();
    ensure!(
        unsafe { GetClientRect(window, &mut client) } != 0,
        "reading Deck client area"
    );
    Ok((client.right - client.left, client.bottom - client.top))
}

fn top_edge_hit_test(window: HWND) -> Result<isize> {
    let mut rect = RECT::default();
    ensure!(
        unsafe { GetWindowRect(window, &mut rect) } != 0,
        "reading Deck bounds for hit test"
    );
    let x = (rect.left + rect.right) / 2;
    let y = rect.top + 1;
    let lparam = ((((y as i16 as u16) as u32) << 16) | ((x as i16 as u16) as u32)) as isize;
    Ok(unsafe { SendMessageW(window, WM_NCHITTEST, 0, lparam) })
}

fn find_window(pid: u32, class: Option<&str>, title: Option<&str>) -> Option<HWND> {
    let encode = |value: &str| value.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let class = class.map(encode);
    let title = title.map(encode);
    let mut window = std::ptr::null_mut();
    loop {
        window = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                window,
                class.as_ref().map_or(null(), |value| value.as_ptr()),
                title.as_ref().map_or(null(), |value| value.as_ptr()),
            )
        };
        if window.is_null() {
            return None;
        }
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner == pid {
            return Some(window);
        }
    }
}

fn visible(window: HWND) -> bool {
    unsafe { IsWindowVisible(window) != 0 }
}

fn until<T>(description: &str, mut probe: impl FnMut() -> Option<T>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(result) = probe() {
            return Ok(result);
        }
        ensure!(Instant::now() < deadline, "waiting for {description}");
        sleep(Duration::from_millis(20));
    }
}

fn post(window: HWND, message: u32, wparam: usize, lparam: isize) -> Result<()> {
    ensure!(
        unsafe { PostMessageW(window, message, wparam, lparam) } != 0,
        "posting window message {message:#x}"
    );
    Ok(())
}

fn click_header(window: HWND, inset: i32) -> Result<()> {
    let mut client = RECT::default();
    ensure!(
        unsafe { GetClientRect(window, &mut client) } != 0,
        "reading Deck client area"
    );
    let dpi = unsafe { GetDpiForWindow(window) } as i32;
    let x = client.right - inset * dpi / 96;
    let y = 18 * dpi / 96;
    let position = ((y << 16) | x) as isize;
    post(window, WM_MOUSEMOVE, 0, position)?;
    post(window, WM_LBUTTONDOWN, 1, position)?;
    post(window, WM_LBUTTONUP, 0, position)?;
    Ok(())
}

#[derive(Debug)]
enum TrayEntry {
    Icon,
    Menu,
}

fn hide_and_reopen(
    window: HWND,
    tray: HWND,
    entry: TrayEntry,
    expected: WindowState,
) -> Result<()> {
    const TRAY_MESSAGE: u32 = WM_APP + 1;
    post(window, WM_CLOSE, 0, 0)?;
    until("hidden Deck window", || (!visible(window)).then_some(()))?;
    ensure!(
        unsafe { IsWindow(window) } != 0,
        "closing Deck destroyed its window"
    );
    match entry {
        TrayEntry::Icon => post(tray, TRAY_MESSAGE, 0, NIN_SELECT as isize)?,
        // Deliver the command TrackPopupMenu posts for its Open Deck item.
        TrayEntry::Menu => post(tray, WM_COMMAND, 1, 0)?,
    }
    until("reopened Deck window", || visible(window).then_some(()))?;
    let actual = window_state(window)?;
    assert_eq!(actual, expected, "window state changed after {entry:?}");
    eprintln!("{entry:?}: {actual:?}");
    Ok(())
}
