"""Verify Windows Desktop scrollback, history search, tabs/panes, mouse click focus, settings/plugins, and window lifecycle."""
import json
import re
import subprocess
import time

from scenario import expect_shell_output, running, wait_for


def wait_for_route(cli, env, desktop, description, accepts):
    clients = ""

    def selected():
        nonlocal clients
        clients = subprocess.check_output([cli, "control", "clients"], env=env, text=True, timeout=5)
        routes = []
        for line in clients.splitlines():
            fields = line.split()[1:]
            route = dict(field.split("=", 1) for field in fields if "=" in field)
            if "pane-writer" in route and "terminal" in route and route.get("mode") == "Passthrough":
                pane, _ = route["pane-writer"].rsplit("/", 1)
                routes.append((pane, route["terminal"]))
        if len(routes) == 1 and accepts(routes[0]):
            return routes[0]

    try:
        return wait_for(description, selected, desktop)
    except AssertionError as error:
        raise AssertionError(f"{error}\nLast daemon client view:\n{clients}") from error


def verify_lifecycle(ui, desktop, window, root, *, cli, desktop_bin, env, state, log, processes):
    def mark(marker, value="$kept"):
        return f"[IO.File]::WriteAllText((Join-Path $env:CORVID_UI_ROOT '{marker}'), {value})"

    def expect(marker, command, expected, *, app=desktop, win=window, probe=False):
        expect_shell_output(ui, app, win, root / marker, command, expected, probe=probe)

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

    def read_layout():
        return subprocess.check_output([cli, "control", "workspaces"], env=env, text=True, timeout=5)

    def wait_for_layout(*, tabs, panes):
        deadline = time.monotonic() + 5
        while True:
            layout = read_layout()
            if (len(re.findall(r"^  tab ", layout, re.M)) == tabs
                    and len(re.findall(r"^    pane ", layout, re.M)) == panes):
                return
            assert time.monotonic() < deadline, layout
            time.sleep(0.05)

    def tab_order():
        return re.findall(r"^  tab ([\da-f-]+)", read_layout(), re.M)

    def wait_for_tab_order(expected):
        deadline = time.monotonic() + 5
        while (actual := tab_order()) != expected:
            assert time.monotonic() < deadline, (actual, expected)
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
    first = wait_for_route(cli, env, desktop, "initial tab input route", lambda route: True)
    expect("first", "$kept='preserved'; " + mark("first"), "preserved", probe=True)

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

    print("CHECK tabs & panes (create, preview/cancel, reorder, split, click focus, close)", flush=True)
    ui.keys(window, "leader", "t", "n")
    second = wait_for_route(cli, env, desktop, "second tab input route", lambda route: route != first)
    wait_for_layout(tabs=2, panes=2)

    ui.keys(window, "leader", "t", "h", "escape")
    wait_for_route(cli, env, desktop, "tab preview cancel keeps second tab", lambda route: route == second)

    order = tab_order()
    assert len(order) == 2, order
    ui.keys(window, "leader", "t", "lbracket", "escape")
    wait_for_tab_order(order[::-1])
    ui.keys(window, "leader", "t", "rbracket", "escape")
    wait_for_tab_order(order)

    ui.keys(window, "leader", "p", "r")
    split = wait_for_route(cli, env, desktop, "split right pane input route", lambda route: route != second)
    wait_for_layout(tabs=2, panes=3)

    ui.click(window, width // 4, height // 2)
    wait_for_route(cli, env, desktop, "mouse click focus to left pane", lambda route: route == second)
    ui.click(window, width * 3 // 4, height // 2)
    wait_for_route(cli, env, desktop, "mouse click focus to right pane", lambda route: route == split)

    ui.keys(window, "leader", "p", "h", "return")
    wait_for_route(cli, env, desktop, "pane focus back to left", lambda route: route == second)
    ui.keys(window, "leader", "p", "l", "x")
    wait_for_layout(tabs=2, panes=2)

    ui.keys(window, "leader", "p", "d")
    split2 = wait_for_route(cli, env, desktop, "split down pane input route", lambda route: route != second)
    wait_for_layout(tabs=2, panes=3)
    ui.keys(window, "leader", "p", "k", "return")
    wait_for_route(cli, env, desktop, "pane focus up", lambda route: route == second)
    ui.keys(window, "leader", "p", "j", "return")
    wait_for_route(cli, env, desktop, "pane focus down", lambda route: route == split2)
    ui.keys(window, "leader", "p", "x")
    wait_for_layout(tabs=2, panes=2)

    ui.keys(window, "leader", "t", "h", "return")
    wait_for_route(cli, env, desktop, "switch back to first tab", lambda route: route == first)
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
    assert desktop.wait(timeout=15) == 0, "Windows Desktop failed while quitting"
    wait_for_saved_windows(1)

    app2 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log))
    window2 = wait_for("restored Desktop window", lambda: ui.window(app2.pid), app2)
    wait_for_route(cli, env, app2, "reattached first tab", lambda route: route == first)
    expect("relaunch-1", mark("relaunch-1"), "preserved", app=app2, win=window2, probe=True)

    print("CHECK New window, Alt+F4 close, and final window relaunch preservation", flush=True)
    ui.run_command(window2, "New window")
    wait_for("two Desktop windows", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    extra = next(h for h in ui.windows(app2.pid) if h != window2)
    ui.keys(extra, "alt-f4")
    wait_for("one Desktop window after Alt+F4", lambda: len(ui.windows(app2.pid)) == 1, app2)
    wait_for_saved_windows(1)

    ui.keys(window2, "alt-f4")
    assert app2.wait(timeout=15) == 0, "Windows Desktop failed closing its last window"
    wait_for_saved_windows(1)

    app3 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log))
    window3 = wait_for("restored final Desktop window", lambda: ui.window(app3.pid), app3)
    wait_for_route(cli, env, app3, "reattached first tab after final Alt+F4", lambda route: route == first)
    expect("relaunch-2", mark("relaunch-2"), "preserved", app=app3, win=window3, probe=True)
