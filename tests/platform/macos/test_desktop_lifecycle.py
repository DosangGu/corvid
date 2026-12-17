"""Verify macOS Desktop scrollback, wheel protocols, chords, mouse, tabs/panes, TUI attach, settings/plugins, and window lifecycle."""
from contextlib import contextmanager
import json
import os
import pty
import re
import shlex
import subprocess
import sys
import termios
import threading
import time

from .test_desktop_paste import wait_for_route
from scenario import expect_shell_output, running, wait_for


def verify_lifecycle(ui, desktop, window, root, *, cli, desktop_bin, env, state, log, processes):
    def expect(marker, script, expected, *, app=desktop, win=window, probe=False):
        path = root / marker
        command = f'{script}printf %s "$kept" > {shlex.quote(str(path))}'
        expect_shell_output(ui, app, win, path, command, expected, probe=probe)

    def wait_for_clipboard(marker, description, *, copy=False):
        deadline = time.monotonic() + 5
        while True:
            if copy:
                ui.keys(window, "copy")
            clipboard = ui.clipboard()
            if marker in clipboard.splitlines():
                return
            assert time.monotonic() < deadline, (
                f"{description}: clipboard tail {clipboard[-500:]!r}"
            )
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

    def writers():
        clients = subprocess.check_output([cli, "control", "clients"], env=env, text=True, timeout=5)
        return [
            line for line in clients.splitlines()
            if "pane-writer=" in line and "mode=Passthrough" in line
        ]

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
    expect("first", "kept=preserved; ", "preserved", probe=True)

    print("CHECK scrollback via macOS scroll wheel + Cmd+C", flush=True)
    history_ready = root / "history-ready"
    ui.submit(window, f"seq -f 'scroll-row-%03g' 1 240; printf ready > {shlex.quote(str(history_ready))}")
    wait_for("history-ready", lambda: history_ready.is_file() and history_ready.read_text() == "ready", desktop)
    width, height = ui.window_size(window)
    cx, cy = width // 2, height // 2
    ui.scroll(window, cx, cy, 4, count=12)
    time.sleep(0.15)
    ui.keys(window, "home")
    wait_for_clipboard(b"scroll-row-001", "wheel did not open shell history", copy=True)

    ui.scroll(window, cx, cy, -6, count=60)
    time.sleep(0.25)
    scroll_live = root / "scroll-live"
    ui.submit(window, f"printf live > {shlex.quote(str(scroll_live))}")
    wait_for("scroll-live", lambda: scroll_live.is_file() and scroll_live.read_text() == "live", desktop)

    print("CHECK foreground program scrollback (non-alt-screen)", flush=True)
    program_ready = root / "program-ready"
    program_input = root / "program-input"
    program = root / "reader.py"
    program.write_text(
        "from pathlib import Path\n"
        "print('\\033[2J\\033[H\\033[3J', end='')\n"
        "for row in range(1, 301): print(f'\\033[32magent-{row:03}\\033[0m')\n"
        f"Path({str(program_ready)!r}).write_text('ready')\n"
        f"Path({str(program_input)!r}).write_text(input())\n",
        encoding="utf-8",
    )
    ui.submit(window, shlex.join([sys.executable, "-u", str(program)]))
    wait_for("program-ready", lambda: program_ready.is_file() and program_ready.read_text() == "ready", desktop)
    wait_for_clipboard(b"agent-300", "foreground program did not render final row", copy=True)
    ui.scroll(window, cx, cy, 4, count=12)
    time.sleep(0.15)
    ui.keys(window, "home")
    wait_for_clipboard(b"agent-001", "foreground program scrollback is unreachable", copy=True)
    ui.scroll(window, cx, cy, -6, count=60)
    time.sleep(0.25)
    ui.scroll(window, cx, cy, 3, count=2)
    ui.submit(window, "still-live")
    wait_for("program-input", lambda: program_input.is_file() and program_input.read_text() == "still-live", desktop)

    print("CHECK mouse drag text selection + Cmd+C copy", flush=True)
    drag_ready = root / "drag-ready"
    ui.submit(window, f"printf '\\033[2J\\033[H%s\\n' DRAG_SELECT_94821; printf ready > {shlex.quote(str(drag_ready))}")
    wait_for("drag-ready", lambda: drag_ready.is_file() and drag_ready.read_text() == "ready", desktop)
    time.sleep(0.15)
    subprocess.run(["pbcopy"], input=b"", check=True, timeout=5)
    ui.drag(window, 10, 54, 340, 54)
    wait_for_clipboard(b"DRAG_SELECT_94821", "drag selection did not copy target text", copy=True)

    print("CHECK alternate-screen wheel protocols (cursor & mouse SGR)", flush=True)
    probe = root / "wheel-probe.py"
    probe.write_text(
        "import os, sys, termios, tty\nfrom pathlib import Path\n"
        "mode, ready, result = sys.argv[1:]\n"
        "saved = termios.tcgetattr(0)\ntty.setraw(0)\n"
        "try:\n"
        "    os.write(1, b'\\x1b[?1049h' + (b'\\x1b[?1000h\\x1b[?1006h' if mode == 'mouse' else b'\\x1b[?1h'))\n"
        "    Path(ready).write_text('ready')\n"
        "    data = b''\n"
        "    while b'!' not in data: data += os.read(0, 256)\n"
        "    Path(result).write_text(data.partition(b'!')[0].hex())\n"
        "finally:\n"
        "    os.write(1, b'\\x1b[?1000l\\x1b[?1006l\\x1b[?1l\\x1b[?1049l')\n"
        "    termios.tcsetattr(0, termios.TCSANOW, saved)\n",
        encoding="utf-8",
    )
    for mode in ("cursor", "mouse"):
        ready = root / f"{mode}-ready"
        result = root / f"{mode}-wheel"
        ui.submit(window, shlex.join([sys.executable, str(probe), mode, str(ready), str(result)]))
        wait_for(f"{mode}-ready", lambda: ready.is_file() and ready.read_text() == "ready", desktop)
        time.sleep(0.3)
        ui.scroll(window, cx, cy, 3, count=1)
        time.sleep(0.25)
        ui.scroll(window, cx, cy, -3, count=1)
        time.sleep(0.15)
        ui.keys(window, "bang")
        wait_for(f"{mode}-wheel", lambda: result.is_file() and bool(result.read_text()), desktop)
        data = bytes.fromhex(result.read_text())
        pattern = (rb"(?:\x1bOA)+(?:\x1bOB)+" if mode == "cursor" else
                   rb"(?:\x1b\[<64;\d+;\d+M)+(?:\x1b\[<65;\d+;\d+M)+")
        assert re.fullmatch(pattern, data), f"unexpected {mode} wheel input: {data!r}"

    print("CHECK raw terminal chord forwarding", flush=True)
    chord_probe = root / "chord-probe.py"
    chord_ready = root / "chords-ready"
    chord_marker = root / "terminal-chords"
    chord_probe.write_text(
        "import os, sys, termios, tty\nfrom pathlib import Path\n"
        "ready, result = map(Path, sys.argv[1:])\n"
        "saved = termios.tcgetattr(0)\n"
        "data = bytearray()\n"
        "try:\n"
        "    tty.setraw(0)\n"
        "    ready.write_text('ready')\n"
        "    while b'\\r' not in data:\n"
        "        chunk = os.read(0, 256)\n"
        "        if not chunk:\n"
        "            break\n"
        "        data.extend(chunk)\n"
        "finally:\n"
        "    termios.tcsetattr(0, termios.TCSANOW, saved)\n"
        "result.write_bytes(data.partition(b'\\r')[0])\n",
        encoding="utf-8",
    )
    ui.submit(window, shlex.join([sys.executable, str(chord_probe), str(chord_ready), str(chord_marker)]))
    wait_for("chords-ready", lambda: chord_ready.is_file() and chord_ready.read_text() == "ready", desktop)
    ui.keys(window, "shift-return", "ctrl-home", "shift-delete", "ctrl-shift-x", "ctrl-v", "shift-tab", "return")
    wait_for("terminal-chords", lambda: chord_marker.is_file(), desktop)
    chords = chord_marker.read_bytes()
    assert chords == b"\x1b[13;2u\x1b[1;5H\x1b[3;2~\x1b[120;6u\x16\x1b[Z", (
        f"unexpected terminal chords: {chords!r}"
    )

    print("CHECK history search via Command Palette + Cmd+V + Cmd+C", flush=True)
    search_ready = root / "search-ready"
    ui.submit(window, f"seq -f 'search-item-%03g' 1 75; printf ready > {shlex.quote(str(search_ready))}")
    wait_for("search-ready", lambda: search_ready.is_file() and search_ready.read_text() == "ready", desktop)
    ui.run_command(window, "Search terminal history")
    time.sleep(0.2)
    ui.paste_text(window, "search-item-001")
    wait_for_clipboard(b"search-item-001", "history search did not locate older row", copy=True)
    ui.keys(window, "escape")

    print("CHECK tabs & panes (create, preview/cancel, reorder, split, mouse click/drag, close)", flush=True)
    ui.submit(window, "printf '\\033]2;AlphaTab0123\\007'")
    ui.keys(window, "leader", "t", "n")
    second = wait_for_route(cli, env, desktop, "second tab input route", lambda route: route != first)
    wait_for_layout(tabs=2, panes=2)
    ui.submit(window, "printf '\\033]2;BetaTab00123\\007'")

    ui.keys(window, "leader", "t", "h", "escape")
    wait_for_route(cli, env, desktop, "tab preview cancel keeps second tab", lambda route: route == second)

    order = tab_order()
    assert len(order) == 2, order
    ui.keys(window, "leader", "t", "lbracket", "escape")
    wait_for_tab_order(order[::-1])
    wait_for_route(cli, env, desktop, "tab reorder left keeps second tab", lambda route: route == second)
    ui.keys(window, "leader", "t", "rbracket", "escape")
    wait_for_tab_order(order)

    # Mouse click switching & drag-to-reorder between tabs.
    wait_for("tab titles in daemon layout",
             lambda: "AlphaTab0123" in read_layout() and "BetaTab00123" in read_layout(),
             desktop)
    time.sleep(0.3)

    def find_tab_center(label, fallback):
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            if pos := ui.ax_button(desktop.pid, label):
                return pos
            time.sleep(0.1)
        return fallback

    t1 = find_tab_center("AlphaTab0123", (120, 20))
    t2 = find_tab_center("BetaTab00123", (230, 20))
    ui.click(window, *t1)
    wait_for_route(cli, env, desktop, "tab mouse click to AlphaTab0123", lambda route: route == first)
    ui.click(window, *t2)
    wait_for_route(cli, env, desktop, "tab mouse click to BetaTab00123", lambda route: route == second)

    ui.keys(window, "leader", "p", "r")
    split = wait_for_route(cli, env, desktop, "split right pane input route", lambda route: route != second)
    wait_for_layout(tabs=2, panes=3)
    split_ready = root / "split-right-ready"
    expect_shell_output(
        ui, desktop, window, split_ready,
        f"printf ready > {shlex.quote(str(split_ready))}", "ready", probe=True,
    )

    # Mouse click focus between left and right split panes.
    ui.click(window, width // 4, height // 2)
    wait_for_route(cli, env, desktop, "mouse click focus to left pane", lambda route: route == second)
    ui.click(window, width * 3 // 4, height // 2)
    wait_for_route(cli, env, desktop, "mouse click focus to right pane", lambda route: route == split)

    ui.keys(window, "leader", "p", "h", "return")
    wait_for_route(cli, env, desktop, "pane focus back to left", lambda route: route == second)
    ui.keys(window, "leader", "p", "l", "x")
    wait_for_layout(tabs=2, panes=2)
    wait_for_route(cli, env, desktop, "closing right pane keeps left", lambda route: route == second)

    ui.keys(window, "leader", "p", "d")
    split2 = wait_for_route(cli, env, desktop, "split down pane input route", lambda route: route != second)
    wait_for_layout(tabs=2, panes=3)
    ui.keys(window, "leader", "p", "k", "return")
    wait_for_route(cli, env, desktop, "pane focus up", lambda route: route == second)
    ui.keys(window, "leader", "p", "j", "return")
    wait_for_route(cli, env, desktop, "pane focus down", lambda route: route == split2)
    ui.keys(window, "leader", "p", "x")
    wait_for_layout(tabs=2, panes=2)
    wait_for_route(cli, env, desktop, "closing bottom pane returns to top", lambda route: route == second)

    ui.keys(window, "leader", "t", "h", "return")
    wait_for_route(cli, env, desktop, "switch back to first tab", lambda route: route == first)
    expect("first-retained", "", "preserved", probe=True)

    print("CHECK Settings & Plugins windows open & Cmd+W close", flush=True)
    ui.run_command(window, "Settings")
    wait_for("Corvid Settings window",
             lambda: len(ui.windows(desktop.pid)) == 2 and "Corvid Settings" in ui.window_titles(desktop.pid),
             desktop)
    ui.keys(window, "close-window")
    wait_for("Corvid Settings window closed",
             lambda: len(ui.windows(desktop.pid)) == 1 and "Corvid Settings" not in ui.window_titles(desktop.pid),
             desktop)

    ui.run_command(window, "Plugins")
    wait_for("Corvid Plugins window",
             lambda: len(ui.windows(desktop.pid)) == 2 and "Corvid Plugins" in ui.window_titles(desktop.pid),
             desktop)
    ui.keys(window, "close-window")
    wait_for("Corvid Plugins window closed",
             lambda: len(ui.windows(desktop.pid)) == 1 and "Corvid Plugins" not in ui.window_titles(desktop.pid),
             desktop)

    print("CHECK simultaneous Desktop + TUI attach & reattach", flush=True)
    tui_shell_ready = root / "tui-shell-ready"
    tui_marker = root / "tui-input"
    tui_shell = (
        f"printf ready > {shlex.quote(str(tui_shell_ready))} && "
        "IFS= read -r value && "
        f'printf %s "$value" > {shlex.quote(str(tui_marker))} && exec /bin/sh'
    )

    @contextmanager
    def attach_tui(*arguments):
        master, slave = pty.openpty()
        def drain():
            while True:
                try:
                    if not os.read(master, 4096):
                        break
                except OSError:
                    break
        try:
            termios.tcsetwinsize(slave, (24, 80))
            tui = subprocess.Popen(
                [cli, "attach", *arguments],
                stdin=slave, stdout=slave, stderr=slave,
                env=dict(env, TERM="xterm-256color"),
            )
            threading.Thread(target=drain, daemon=True).start()
            try:
                yield tui, master
            finally:
                if tui.poll() is None:
                    tui.terminate()
                    tui.wait(timeout=10)
        finally:
            os.close(slave)
            os.close(master)

    def wait_for_tui_writer(tui, previous=None):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            active = {line.split()[0]: line for line in writers()}
            if len(active) == 2:
                other = [w for w, line in active.items() if f"terminal={first[1]}" not in line]
                if len(other) == 1 and other[0] != previous:
                    term = re.search(r" terminal=(\S+)", active[other[0]])
                    if term:
                        return other[0], term[1]
            assert tui.poll() is None, f"TUI exited with {tui.returncode}"
            time.sleep(0.1)
        raise AssertionError("Desktop and TUI did not attach together")

    with attach_tui("--new-workspace", "TUI", "--", "/bin/sh", "-c", tui_shell) as (tui, master):
        tui_writer, tui_term = wait_for_tui_writer(tui)
        wait_for("tui-shell-ready", lambda: tui_shell_ready.is_file() and tui_shell_ready.read_text() == "ready", desktop)
        time.sleep(0.3)
        os.write(master, b"tui-ready\r")
        wait_for("tui-ready", lambda: tui_marker.is_file() and tui_marker.read_text() == "tui-ready", desktop)
    wait_for_route(cli, env, desktop, "Desktop writer kept after TUI detach", lambda route: route == first)
    with attach_tui("TUI") as (tui, master):
        _, resumed = wait_for_tui_writer(tui, previous=tui_writer)
        assert resumed == tui_term, "TUI reattach replaced the terminal"
        time.sleep(0.3)
        os.write(master, f"printf resumed > {shlex.quote(str(tui_marker))}\r".encode())
        wait_for("tui-resumed", lambda: tui_marker.is_file() and tui_marker.read_text() == "resumed", desktop)
    expect("after-tui", "", "preserved", probe=True)

    print("CHECK 1-window Cmd+Q & relaunch shell continuity", flush=True)
    wait_for_saved_windows(1)
    ui.keys(window, "quit")
    assert desktop.wait(timeout=15) == 0, "Desktop failed while quitting"
    wait_for_saved_windows(1)

    app2 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log, children=True))
    window2 = wait_for("restored Desktop window", lambda: ui.window(app2.pid), app2)
    wait_for_route(cli, env, app2, "reattached first tab", lambda route: route == first)
    expect("relaunch-1", "", "preserved", app=app2, win=window2, probe=True)

    print("CHECK multi-window Cmd+Shift+N & Cmd+W", flush=True)
    ui.keys(window2, "new-window")
    wait_for("two Desktop windows", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    wait_for_route(cli, env, app2, "new window did not displace first writer", lambda route: route == first)

    ui.keys(window2, "close-window")
    wait_for("one Desktop window after Cmd+W", lambda: len(ui.windows(app2.pid)) == 1, app2)
    wait_for_saved_windows(1)
    wait_for_route(cli, env, app2, "closing extra window kept first writer", lambda route: route == first)

    print("CHECK New workspace folder picker & pwd -P", flush=True)
    project = root / "project folder"
    project.mkdir()
    ui.run_command(window2, "New workspace")
    time.sleep(0.6)
    ui.keys(window2, "shift-tab")
    time.sleep(0.2)
    ui.paste_text(window2, "/project")
    time.sleep(0.4)
    ui.keys(window2, "tab")
    time.sleep(0.5)
    ui.keys(window2, "return")
    ws_route = wait_for_route(cli, env, app2, "new workspace terminal route", lambda route: route != first)
    ws_marker = root / "workspace"
    cwd = shlex.quote(str(project.resolve()))
    ws_cmd = f'test "$(pwd -P)" = {cwd} && printf preserved > {shlex.quote(str(ws_marker))}'
    expect_shell_output(ui, app2, window2, ws_marker, ws_cmd, "preserved", probe=True)

    print("CHECK 2-window Cmd+Q, relaunch restoration, 0-window persistence, and on_reopen", flush=True)
    ui.keys(window2, "new-window")
    wait_for("two Desktop windows before Cmd+Q", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    ui.keys(window2, "quit")
    assert app2.wait(timeout=15) == 0, "Desktop failed while quitting with 2 windows"
    wait_for_saved_windows(2)

    app3 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log, children=True))
    wait_for("two restored Desktop windows", lambda: len(ui.windows(app3.pid)) == 2, app3)
    wait_for_saved_windows(2)
    wait_for_route(cli, env, app3, "reattached new workspace across 2-window restore", lambda route: route == ws_route)

    app3_handle = (str(app3.pid), "0")
    ui.keys(app3_handle, "close-window")
    wait_for("one Desktop window remaining", lambda: len(ui.windows(app3.pid)) == 1, app3)
    ui.keys(app3_handle, "close-window")
    wait_for("zero Desktop windows remaining", lambda: len(ui.windows(app3.pid)) == 0, app3)
    wait_for_saved_windows(0)
    time.sleep(0.4)
    assert app3.poll() is None, "macOS Desktop exited after closing its last window"

    ui.reopen(app3.pid)
    wait_for("reopened Desktop window after on_reopen", lambda: len(ui.windows(app3.pid)) == 1, app3)

    ui.keys(app3_handle, "quit")
    assert app3.wait(timeout=15) == 0, "macOS Desktop failed to quit after reopen"
