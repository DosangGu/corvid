"""Verify Windows Desktop scrollback, history search, tabs/panes, mouse click focus, settings/plugins, and window lifecycle."""
import json
import time

from scenario import expect_shell_output, running, wait_for


def verify_lifecycle(ui, desktop, window, root, *, cli, desktop_bin, env, state, log, processes):
    def mark(marker, value="$kept"):
        return f"[IO.File]::WriteAllText((Join-Path $env:CORVID_UI_ROOT '{marker}'), [string]({value}))"

    def expect(marker, command, expected, *, app=desktop, win=window, probe=False):
        expect_shell_output(ui, app, win, root / marker, command, expected, probe=probe)

    def wait_pid(marker, excluded=(), *, app=desktop, win=window):
        path = root / marker
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            ui.submit(win, mark(marker, "$PID"), clear=True)
            time.sleep(0.8)
            if path.is_file() and path.read_text().strip().isdigit():
                val = int(path.read_text().strip())
                if val not in excluded:
                    return val
        raise AssertionError(f"PowerShell did not write {marker} (excluded={excluded})")

    def expect_pid(marker, expected_pid, *, app=desktop, win=window):
        expect(marker, mark(marker, "$PID"), str(expected_pid), app=app, win=win, probe=True)

    def wait_for_clipboard(marker, description, *, copy=False):
        deadline = time.monotonic() + 5
        while True:
            if copy:
                ui.keys(window, "copy")
            text = ui.clipboard_text()
            if marker in text.splitlines():
                return
            assert time.monotonic() < deadline, f"{description}: clipboard tail {text[-500:]!r}"
            time.sleep(0.05)

    manifest = state / "desktop-view" / "windows.json"

    def wait_for_saved_windows(count):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if manifest.is_file():
                data = json.loads(manifest.read_text(encoding="utf-8"))
                if len(data["windows"]) == count:
                    return
            time.sleep(0.1)
        raise AssertionError(f"Desktop did not save {count} windows")

    print("CHECK initial shell & continuity variable", flush=True)
    expect("first", "$kept='preserved'; " + mark("first"), "preserved", probe=True)
    pid1 = wait_pid("pid1")

    print("CHECK scrollback via Win32 wheel + Ctrl+Shift+C", flush=True)
    history_ready = root / "history-ready"
    ui.submit(window, "1..240 | ForEach-Object { 'scroll-row-{0:D3}' -f $_ }; " + mark("history-ready", "'ready'"))
    wait_for("history-ready", lambda: history_ready.is_file() and history_ready.read_text() == "ready", desktop)
    width, height = ui.window_size(window)
    cx, cy = width // 2, height // 2
    ui.scroll(window, cx, cy, 4, count=12)
    time.sleep(0.15)
    ui.keys(window, "home")
    wait_for_clipboard("scroll-row-001", "wheel did not open shell history", copy=True)

    ui.scroll(window, cx, cy, -6, count=60)
    time.sleep(0.25)
    expect("scroll-live", mark("scroll-live", "'live'"), "live", probe=True)

    print("CHECK history search via Command Palette + Ctrl+V + Ctrl+Shift+C", flush=True)
    search_ready = root / "search-ready"
    ui.submit(window, "1..75 | ForEach-Object { 'search-item-{0:D3}' -f $_ }; " + mark("search-ready", "'ready'"))
    wait_for("search-ready", lambda: search_ready.is_file() and search_ready.read_text() == "ready", desktop)
    ui.run_command(window, "Search terminal history")
    time.sleep(0.2)
    ui.paste_text(window, "search-item-001")
    wait_for_clipboard("search-item-001", "history search did not locate older row", copy=True)
    ui.keys(window, "escape")

    print("CHECK tabs & panes (create, preview/cancel, split, click focus, close)", flush=True)
    ui.keys(window, "leader", "t", "n")
    pid2 = wait_pid("pid2", excluded=(pid1,))

    ui.keys(window, "leader", "t", "h", "escape")
    expect_pid("preview-cancel-pid", pid2)

    ui.keys(window, "leader", "p", "r")
    pid3 = wait_pid("pid3", excluded=(pid1, pid2))

    ui.click(window, width // 4, height // 2)
    expect_pid("click-left-pid", pid2)
    ui.click(window, width * 3 // 4, height // 2)
    expect_pid("click-right-pid", pid3)

    ui.keys(window, "leader", "p", "x")
    expect_pid("after-close-right-pid", pid2)

    ui.keys(window, "leader", "p", "d")
    pid4 = wait_pid("pid4", excluded=(pid1, pid2, pid3))
    ui.keys(window, "leader", "p", "k", "return")
    expect_pid("focus-up-pid", pid2)
    ui.keys(window, "leader", "p", "j", "return")
    expect_pid("focus-down-pid", pid4)
    ui.keys(window, "leader", "p", "x")
    expect_pid("after-close-bottom-pid", pid2)

    ui.keys(window, "leader", "t", "h", "return")
    expect_pid("back-to-tab1-pid", pid1)
    expect("first-retained", mark("first-retained"), "preserved", probe=True)

    print("CHECK Settings & Plugins windows open & Escape close", flush=True)
    for title, cmd in (("Corvid Settings", "Settings"), ("Corvid Plugins", "Plugins")):
        ui.run_command(window, cmd)
        wait_for(f"{title} window",
                 lambda: len(ui.windows(desktop.pid)) == 2 and title in ui.window_titles(desktop.pid),
                 desktop)
        sub = next(h for h in ui.windows(desktop.pid) if h != window)
        ui.keys(sub, "escape")
        wait_for(f"{title} window closed",
                 lambda: len(ui.windows(desktop.pid)) == 1 and title not in ui.window_titles(desktop.pid),
                 desktop)

    print("CHECK Quit & relaunch shell continuity", flush=True)
    wait_for_saved_windows(1)
    ui.run_command(window, "Quit Corvid Desktop")
    assert desktop.wait(timeout=30) == 0, "Windows Desktop failed while quitting"
    wait_for_saved_windows(1)

    app2 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log))
    window2 = wait_for("restored Desktop window", lambda: ui.window(app2.pid), app2)
    expect_pid("relaunch-1-pid", pid1, app=app2, win=window2)
    expect("relaunch-1", mark("relaunch-1"), "preserved", app=app2, win=window2, probe=True)

    print("CHECK New window, Alt+F4 close, and final window relaunch preservation", flush=True)
    ui.run_command(window2, "New window")
    wait_for("two Desktop windows", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    extra = next(h for h in ui.windows(app2.pid) if h != window2)
    ui.close_window(extra)
    wait_for("one Desktop window after closing extra", lambda: len(ui.windows(app2.pid)) == 1, app2)
    wait_for_saved_windows(1)
    time.sleep(0.3)

    ui.close_window(window2)
    assert app2.wait(timeout=30) == 0, "Windows Desktop failed closing its last window"
    wait_for_saved_windows(1)

    app3 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log))
    window3 = wait_for("restored final Desktop window", lambda: ui.window(app3.pid), app3)
    expect_pid("relaunch-2-pid", pid1, app=app3, win=window3)
    expect("relaunch-2", mark("relaunch-2"), "preserved", app=app3, win=window3, probe=True)
