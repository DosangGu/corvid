#!/usr/bin/env python3
"""Exercise Linux Desktop UI interactions under an isolated X11 display."""
import argparse
from contextlib import contextmanager
import os
import platform
import pty
import json
from pathlib import Path
import re
import shlex
import shutil
import signal
import sys
import subprocess
import tarfile
import tempfile
import termios
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tests/ui"))
import monitor_fixture

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("assets", type=Path, nargs="?", help="directory containing the Desktop archive")
parser.add_argument("--build", type=Path, help="directory containing built Desktop and runtime binaries")
selection = parser.add_mutually_exclusive_group()
selection.add_argument("--paste-only", action="store_true", help="run the tab and Unicode paste smoke test")
selection.add_argument("--deck-only", action="store_true", help="run the Agent Deck window smoke test")
selection.add_argument("--standalone-daemon", action="store_true", help="attach Desktop and TUI to corvidd")
args = parser.parse_args()
if (args.assets is None) == (args.build is None):
    parser.error("provide either an assets directory or --build")
if args.standalone_daemon and not args.build:
    parser.error("--standalone-daemon requires --build")

with (tempfile.TemporaryDirectory(prefix=".corvid-desktop-smoke-", dir=Path.home()) as directory,
      tempfile.TemporaryDirectory(prefix=".cvr-", dir=Path.home()) as runtime_directory):
    root = Path(directory)
    if args.build:
        for binary in ["corvid", "corvidd", "corvid-desktop"]:
            shutil.copy2(args.build / binary, root / binary)
        if not args.standalone_daemon:
            for plugin, binary in [("agent-deck", "corvid-agent-deck"),
                                   ("ai-agents", "corvid-ai-agents")]:
                plugin_dir = root / "plugins" / plugin
                plugin_dir.mkdir(parents=True, exist_ok=True)
                shutil.copy2(args.build / binary, plugin_dir / binary)
                shutil.copy2(ROOT / "plugins" / plugin / "plugin.json", plugin_dir / "plugin.json")
    else:
        archive, = args.assets.glob(f"corvid-desktop-*-{platform.machine()}-unknown-linux-gnu.tar.gz")
        with tarfile.open(archive) as stream:
            stream.extractall(root, filter="data")
    runtime = Path(runtime_directory)
    shell_started = root / "shell-started"
    keyboard_ready = root / "keyboard-ready"
    shell_init = root / ".shell-init"
    shell_init.write_text(
        f": > {shlex.quote(str(shell_started))}\n"
        f"corvid_fixture_ready() {{ printf %s \"$1\" > {shlex.quote(str(keyboard_ready))}; }}\n",
        encoding="utf-8",
    )
    environment = dict(os.environ, HOME=str(root), CORVID_RUNTIME_DIR=str(runtime / "corvid"),
                       CORVID_VIEW_STATE_DIR=str(root / "views"), XDG_STATE_HOME=str(root / "state"),
                       SHELL="/bin/sh", ENV=str(shell_init), XDG_RUNTIME_DIR=str(runtime))
    monitor_state = root / "state/corvid/companion"
    # A foreground process keeps this test in control of the daemon lifecycle.
    daemon_command = [str(root / "corvid"), "daemon"]
    if args.standalone_daemon:
        daemon_command = [str(root / "corvidd"), "--autostarted"]
        environment.pop("TERMINFO", None)
    daemon = subprocess.Popen(daemon_command, env=environment, start_new_session=True)
    manager = subprocess.Popen(["openbox"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    desktop = None
    previous = None
    try:
        for _ in range(80):
            ping = subprocess.run([str(root / "corvid"), "control", "ping"], env=environment, capture_output=True)
            if ping.returncode == 0:
                break
            time.sleep(0.1)
        else:
            raise AssertionError("Daemon did not start")

        # Openbox starts asynchronously. xdotool needs its EWMH activation
        # support, even if a Desktop window is already visible on the display.
        for _ in range(80):
            if manager.poll() is not None:
                raise AssertionError(f"Openbox exited with {manager.returncode}")
            supported = subprocess.check_output(["xprop", "-root", "_NET_SUPPORTED"], text=True)
            if "_NET_ACTIVE_WINDOW" in supported:
                break
            time.sleep(0.1)
        else:
            raise AssertionError("Openbox did not register window activation support")

        desktop = subprocess.Popen([str(root / "corvid-desktop")], env=environment, start_new_session=True)
        def wait_for_icon(title, excluded=()):
            for _ in range(240):
                if desktop.poll() is not None:
                    raise AssertionError(f"Desktop exited with {desktop.returncode}")
                windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
                matches = re.findall(r'(0x[0-9a-f]+) "' + re.escape(title) + '"', windows)
                for window in matches:
                    if window in excluded:
                        continue
                    properties = subprocess.check_output(
                        ["xprop", "-id", window, "WM_CLASS", "_NET_WM_ICON"], text=True,
                    )
                    if ('"Corvid.Desktop"' in properties and "_NET_WM_ICON(CARDINAL)" in properties
                            and "32 x 32" in properties and "128 x 128" in properties):
                        return window
                time.sleep(0.25)
            raise AssertionError(f"{title} did not open with its app identity and icon:\n{windows}")

        window = wait_for_icon("Corvid Desktop")
        reader, monitor_epoch = monitor_fixture.ready(root / "corvid", monitor_state, environment)

        def open_deck():
            # Open Deck after the monitor already synchronized. Only this isolated,
            # empty deck is captured; terminal windows are excluded from the image.
            subprocess.run(["xdotool", "windowactivate", "--sync", window], check=True, timeout=10)
            for _ in range(40):
                subprocess.run(["xdotool", "key", "--clearmodifiers", "--delay", "150",
                                "ctrl+bracketright", "question"], check=True, timeout=10)
                subprocess.run(["xdotool", "type", "--clearmodifiers", "--delay", "100", "Agents"],
                               check=True, timeout=10)
                time.sleep(0.2)
                subprocess.run(["xdotool", "key", "--clearmodifiers", "Return"], check=True, timeout=10)
                for _ in range(10):
                    windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
                    if match := re.search(r'(0x[0-9a-f]+) "Corvid Agent Deck"', windows):
                        deck_window = match[1]
                        break
                    time.sleep(0.1)
                else:
                    subprocess.run(["xdotool", "key", "--clearmodifiers", "Escape"], check=True, timeout=10)
                    time.sleep(0.2)
                    continue
                break
            else:
                raise AssertionError("Agent Deck did not open")
            monitor_fixture.assert_same(reader, monitor_epoch, environment)
            if screenshot := os.environ.get("CORVID_AGENT_DECK_SCREENSHOT"):
                subprocess.run(["xdotool", "windowactivate", "--sync", deck_window], check=True, timeout=10)
                time.sleep(1)
                subprocess.run(["scrot", "--overwrite", "--focused", screenshot], check=True, timeout=10)

            if screenshot := os.environ.get("CORVID_AGENT_DECK_SETTINGS_SCREENSHOT"):
                geometry = subprocess.check_output(
                    ["xdotool", "getwindowgeometry", "--shell", deck_window], text=True
                )
                width = int(re.search(r"^WIDTH=(\d+)$", geometry, re.M)[1])
                subprocess.run(["xdotool", "windowactivate", "--sync", deck_window,
                                "mousemove", "--window", deck_window, str(width - 53), "18", "click", "1"],
                               check=True, timeout=10)
                time.sleep(0.5)
                subprocess.run(["xdotool", "mousemove", "--window", deck_window, "95", "60", "click", "1",
                                "mousemove", "--window", deck_window, "390", "370"],
                               check=True, timeout=10)
                time.sleep(0.5)
                subprocess.run(["scrot", "--overwrite", "--focused", screenshot], check=True, timeout=10)

        if args.deck_only:
            open_deck()
            print("PASS deck-window")
            sys.exit(0)

        def writers():
            clients = subprocess.check_output(
                [str(root / "corvid"), "control", "clients"], env=environment, text=True, timeout=5,
            ).splitlines()
            return [line for line in clients if "pane-writer=" in line]

        def wait_for_writer(retired=None):
            for _ in range(80):
                active = writers()
                if len(active) == 1 and active[0].split()[0] != retired:
                    return active[0].split()[0]
                time.sleep(0.1)
            raise AssertionError("Desktop did not acquire the pane's input route")

        def wait_for_terminal(*, previous=None, expected=None):
            for _ in range(80):
                active = writers()
                if len(active) == 1 and (match := re.search(r" terminal=(\S+)", active[0])):
                    terminal = match[1]
                    if terminal != previous and (expected is None or terminal == expected):
                        wait_for_keyboard(window, active[0].split()[0])
                        if writers() == active:
                            return terminal
                time.sleep(0.1)
            raise AssertionError("Desktop did not select the expected tab's terminal")

        def wait_for_marker(marker, expected):
            for _ in range(80):
                if marker.exists() and marker.read_text(encoding="utf-8") == expected:
                    return
                assert desktop.poll() is None, "Desktop exited while forwarding input"
                time.sleep(0.1)
            raise AssertionError(f"Desktop did not produce {expected!r} in {marker.name}")

        def type_command(command):
            subprocess.run(["xdotool", "type", "--clearmodifiers", "--", command], check=True, timeout=10)
            subprocess.run(["xdotool", "key", "Return"], check=True, timeout=10)

        def x11_window_matches(query, window):
            result = subprocess.run(["xdotool", query], capture_output=True, text=True, timeout=5)
            output = result.stdout.strip()
            return result.returncode == 0 and output.isdecimal() and int(output) == int(window, 16)

        def input_status(window, expected_writer, readiness_token):
            try:
                active = writers()
                writer_matches = len(active) == 1 and active[0].split()[0] == expected_writer
            except subprocess.SubprocessError:
                writer_matches = "unavailable"
            return (
                f"shell started={shell_started.exists()}, "
                f"X11 active={x11_window_matches('getactivewindow', window)}, "
                f"X11 keyboard focus={x11_window_matches('getwindowfocus', window)}, "
                f"expected writer={writer_matches}, "
                f"readiness command received={probe_received(readiness_token)}"
            )

        def probe_received(readiness_token):
            return (
                keyboard_ready.exists()
                and keyboard_ready.read_text(encoding="utf-8") == readiness_token
            )

        def wait_for_keyboard(window, expected_writer):
            subprocess.run(["xdotool", "windowactivate", "--sync", window], check=True, timeout=10)
            # Each transition must acknowledge its own readiness command.
            readiness_token = str(time.monotonic_ns())
            deadline = time.monotonic() + 15
            next_probe = 0.0
            while time.monotonic() < deadline and desktop.poll() is None:
                if probe_received(readiness_token):
                    return readiness_token
                if (time.monotonic() >= next_probe and shell_started.exists()
                        and x11_window_matches("getactivewindow", window)
                        and x11_window_matches("getwindowfocus", window)):
                    # A published writer and X11 focus can precede usable keyboard input.
                    # Clear any incomplete probe before sending another idempotent command.
                    subprocess.run(
                        ["xdotool", "key", "--clearmodifiers", "ctrl+u"], check=True, timeout=10,
                    )
                    type_command(f"corvid_fixture_ready {readiness_token}")
                    next_probe = time.monotonic() + 0.5
                time.sleep(0.05)
            raise AssertionError(
                f"Desktop keyboard input did not become ready ({input_status(window, expected_writer, readiness_token)})"
            )

        def write_marker(window, marker, command):
            wait_for_keyboard(window, wait_for_writer())
            type_command(command)
            wait_for_marker(marker, "preserved")

        def key(window, *chords):
            subprocess.run(["xdotool", "windowactivate", "--sync", window], check=True, timeout=10)
            subprocess.run(["xdotool", "key", "--clearmodifiers", *chords], check=True, timeout=10)

        def command(window, query):
            key(window, "ctrl+bracketright", "question")
            subprocess.run(["xdotool", "type", "--clearmodifiers", query], check=True, timeout=10)
            key(window, "Return")

        def new_tab(window):
            key(window, "ctrl+bracketright", "t", "n")

        def split_right(window):
            key(window, "ctrl+bracketright", "p", "r")

        def prepare_preview(title, text, color=None):
            background = ""
            if color is not None:
                rgb = ";".join(map(str, color))
                background = f"\\033[48;2;{rgb}m"
            type_command(
                f"printf '\\033]2;%s\\007\\033[2J\\033[H{background}%s\\033[0m\\n' "
                + shlex.join([title, text])
            )

        def wait_for_terminal_colors(*colors):
            # Capture the actual Desktop frame. A solid truecolor run comes from
            # the shell's output, even if the tab bar and input route stay put.
            screenshot = root / "terminal-preview.ppm"
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                subprocess.run(
                    ["scrot", "--overwrite", "--format", "ppm", "--window", window, str(screenshot)],
                    check=True, timeout=5,
                )
                header, _, pixels = screenshot.read_bytes().partition(b"\n255\n")
                offsets = [pixels.find(bytes(color) * 8) for color in colors]
                if all(offset >= 0 for offset in offsets):
                    width, height = map(int, header.splitlines()[-1].split())
                    positions = tuple(divmod(offset // 3, width) for offset in offsets)
                    # Sample the blank area well below the shell prompt.
                    blank = 3 * (height * 3 // 4 * width + width // 2)
                    return positions, tuple(pixels[blank:blank + 3])
                time.sleep(0.05)
            raise AssertionError(f"Desktop did not render terminal backgrounds {colors}")

        def read_layout():
            return subprocess.check_output(
                [str(root / "corvid"), "control", "workspaces"], env=environment,
                text=True, timeout=5,
            )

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

        def tab_drag_points():
            screenshot = root / "tab-drag-targets.ppm"
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                subprocess.run(
                    ["scrot", "--overwrite", "--format", "ppm", "--window", window, str(screenshot)],
                    check=True, timeout=5,
                )
                header, _, pixels = screenshot.read_bytes().partition(b"\n255\n")
                width, _ = map(int, header.splitlines()[-1].split())
                points = []
                for y in range(40):
                    row = pixels[3 * y * width:3 * (y + 1) * width]
                    active = row.find(bytes((37, 37, 41)) * 8)
                    preview = row.rfind(bytes((39, 39, 44)) * 8)
                    if 0 <= active < preview:
                        points.append((active // 3 + 4, preview // 3 + 4, y))
                if points:
                    return points[len(points) // 2]
                # The watch can deliver the reordered tabs after the first key press.
                key(window, "Right")
                time.sleep(0.05)
            raise AssertionError("Desktop did not render the active and previewed tabs for a drag")

        def paste_unicode(*, tab_isolation=False):
            pasted = "한글 e\u0301 🐦"
            paste_marker = root / "pasted"
            value = shlex.quote(pasted)
            assignment = f"kept={value}; " if tab_isolation else ""
            paste_command = f"{assignment}printf %s {value} > {shlex.quote(str(paste_marker))}"
            subprocess.run(["xclip", "-selection", "clipboard"], input=paste_command.encode("utf-8"),
                           check=True, timeout=10)
            key(window, "ctrl+shift+v", "Return")
            wait_for_marker(paste_marker, pasted)

        if args.standalone_daemon:
            desktop_writer = wait_for_writer()
            wait_for_keyboard(window, desktop_writer)
            marker = root / "tui-input"
            shell = (
                "infocmp >/dev/null && IFS= read -r value && "
                f'printf %s "$value" > {shlex.quote(str(marker))} && exec /bin/sh'
            )
            @contextmanager
            def attach_tui(*arguments):
                master, slave = pty.openpty()
                try:
                    termios.tcsetwinsize(slave, (24, 80))
                    tui = subprocess.Popen(
                        [str(root / "corvid"), "attach", *arguments],
                        stdin=slave, stdout=slave, stderr=slave,
                        env=dict(environment, TERM="xterm-256color", CORVID_AGENT_MONITOR="0"),
                    )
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
                    if len(active) == 2 and desktop_writer in active:
                        writer, = active.keys() - {desktop_writer}
                        if writer != previous:
                            terminal = re.search(r" terminal=(\S+)", active[writer])
                            if terminal:
                                return writer, terminal[1]
                    assert tui.poll() is None, f"TUI exited with {tui.returncode}"
                    time.sleep(0.1)
                raise AssertionError("Desktop and TUI did not attach together")

            with attach_tui("--new-workspace", "TUI", "--", "/bin/sh", "-c", shell) as (tui, master):
                writer, terminal = wait_for_tui_writer(tui)
                os.write(master, b"tui-ready\r")
                wait_for_marker(marker, "tui-ready")

            assert wait_for_writer() == desktop_writer
            with attach_tui("TUI") as (tui, master):
                _, resumed = wait_for_tui_writer(tui, previous=writer)
                assert resumed == terminal, "TUI reattach replaced the terminal"
                os.write(master, f"printf resumed > {shlex.quote(str(marker))}\r".encode())
                wait_for_marker(marker, "resumed")
                wait_for_keyboard(window, desktop_writer)
            print("PASS standalone daemon with simultaneous Desktop and TUI input")
            sys.exit(0)

        retired = wait_for_writer()
        first_probe = wait_for_keyboard(window, retired)
        first_marker = root / "first"
        type_command(f"kept=preserved; printf %s \"$kept\" > {shlex.quote(str(first_marker))}")
        try:
            wait_for_marker(first_marker, "preserved")
        except AssertionError as error:
            raise AssertionError(
                f"{error} ({input_status(window, retired, first_probe)})"
            ) from error
        if args.paste_only:
            first_terminal = wait_for_terminal()
            new_tab(window)
            wait_for_terminal(previous=first_terminal)
            paste_unicode(tab_isolation=True)
            key(window, "ctrl+bracketright", "bracketleft")
            wait_for_terminal(expected=first_terminal)
            marker = root / "isolated"
            write_marker(window, marker, f'printf %s "$kept" > {shlex.quote(str(marker))}')
            print("PASS desktop-paste")
            sys.exit(0)

        # Scrollback must release the keyboard at the bottom, and an ordinary
        # foreground program that never enabled mouse reporting must keep it.
        def wheel(button, count):
            subprocess.run(["xdotool", "mousemove", "--window", window, "320", "240",
                            "click", "--repeat", str(count), "--delay", "15", str(button)],
                           check=True, timeout=10)

        def wait_for_clipboard(marker, description, *, copy=False):
            deadline = time.monotonic() + 5
            while True:
                if copy:
                    key(window, "ctrl+shift+c")
                clipboard = subprocess.run(
                    ["xclip", "-selection", "clipboard", "-o"], capture_output=True, timeout=5,
                )
                if clipboard.returncode == 0 and marker in clipboard.stdout.splitlines():
                    return
                assert time.monotonic() < deadline, (
                    f"{description}: clipboard tail {clipboard.stdout[-500:]!r}"
                )
                time.sleep(0.05)

        history_ready = root / "history-ready"
        type_command(f"seq -f 'scroll-row-%03g' 1 240; printf ready > {shlex.quote(str(history_ready))}")
        wait_for_marker(history_ready, "ready")
        wheel(4, 30)
        key(window, "Home")
        key(window, "ctrl+shift+c")
        wait_for_clipboard(b"scroll-row-001", "wheel did not open shell history")
        if preview := os.environ.get("CORVID_SCROLL_PREVIEW_DIR"):
            subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview) / "scroll-history.png")],
                           check=True, timeout=10)
        wheel(5, 260)
        live = root / "scroll-live"
        type_command(f"printf live > {shlex.quote(str(live))}")
        wait_for_marker(live, "live")
        if preview:
            subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview) / "scroll-live.png")],
                           check=True, timeout=10)

        program_ready = root / "program-ready"
        program_input = root / "program-input"
        program = root / "reader.py"
        program.write_text(
            "from pathlib import Path\n"
            "print('\\033[2J\\033[H\\033[3J', end='')\n"
            "for row in range(1, 301): print(f'\\033[32magent-{row:03}\\033[0m')\n"
            f"Path({str(program_ready)!r}).write_text('ready')\n"
            f"Path({str(program_input)!r}).write_text(input())\n", encoding="utf-8")
        type_command(f"python3 -u {shlex.quote(str(program))}")
        wait_for_marker(program_ready, "ready")
        wait_for_clipboard(b"agent-300", "foreground program did not render its final row", copy=True)
        wheel(4, 30)
        key(window, "Home")
        key(window, "ctrl+shift+c")
        wait_for_clipboard(b"agent-001", "foreground program scrollback is unreachable")
        if preview:
            subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview) / "agent-history.png")],
                           check=True, timeout=10)
        wheel(5, 260)
        time.sleep(0.25)
        wheel(4, 6)
        type_command("still-live")
        wait_for_marker(program_input, "still-live")

        # Exercise both input protocols in a real foreground PTY. Record only
        # the fixture's synthetic wheel bytes before restoring terminal modes.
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
            "    termios.tcsetattr(0, termios.TCSANOW, saved)\n", encoding="utf-8")
        for mode in ("cursor", "mouse"):
            ready = root / f"{mode}-ready"
            result = root / f"{mode}-wheel"
            type_command(shlex.join(["python3", str(probe), mode, str(ready), str(result)]))
            wait_for_marker(ready, "ready")
            time.sleep(0.3)  # Allow the new mode to reach the rendered frame.
            wheel(4, 1)
            wheel(5, 1)
            subprocess.run(["xdotool", "type", "--clearmodifiers", "!"], check=True, timeout=10)
            for _ in range(80):
                if result.exists() and result.read_text():
                    break
                time.sleep(0.1)
            data = bytes.fromhex(result.read_text())
            pattern = (rb"(?:\x1bOA)+(?:\x1bOB)+" if mode == "cursor" else
                       rb"(?:\x1b\[<64;\d+;\d+M)+(?:\x1b\[<65;\d+;\d+M)+")
            assert re.fullmatch(pattern, data), f"unexpected {mode} wheel input: {data!r}"

        # Capture the forwarded bytes before the shell's line discipline can
        # interpret Ctrl+V or translate a carriage return.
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
        type_command(shlex.join(["python3", str(chord_probe), str(chord_ready), str(chord_marker)]))
        wait_for_marker(chord_ready, "ready")
        # Older xdotool injects Alt with function keys on newer XKB maps.
        # Use Shift+Delete to exercise a modified tilde sequence over X11.
        for chord in ("shift+Return", "alt+b", "ctrl+Home", "shift+Delete", "ctrl+shift+x", "ctrl+v"):
            key(window, chord)
        key(window, "Return")

        deadline = time.monotonic() + 8
        while not chord_marker.exists() and time.monotonic() < deadline:
            assert desktop.poll() is None, "Desktop exited while forwarding terminal chords"
            time.sleep(0.1)
        assert chord_marker.exists(), "Terminal chord probe did not receive Return"
        chords = chord_marker.read_bytes()
        assert chords == b"\x1b[13;2u\x1bb\x1b[1;5H\x1b[3;2~\x1b[120;6u\x16", (
            f"unexpected terminal chords: {chords!r}"
        )

        paste_unicode()
        search_ready = root / "search-ready"
        type_command(f"seq -f 'search-item-%03g' 1 75; printf ready > {shlex.quote(str(search_ready))}")
        wait_for_marker(search_ready, "ready")
        # The workspace must let the focused terminal handle its search shortcut.
        command(window, "Search terminal history")
        subprocess.run(["xdotool", "type", "--clearmodifiers", "search-item-001"], check=True, timeout=10)
        # The history reply and clipboard ownership both arrive asynchronously.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            key(window, "ctrl+shift+c")
            found = subprocess.check_output(["xclip", "-selection", "clipboard", "-o"], timeout=10)
            if b"search-item-001" in found.splitlines():
                break
            time.sleep(0.1)
        else:
            raise AssertionError("history search did not locate the older row")
        if preview_dir := os.environ.get("CORVID_SCROLL_PREVIEW_DIR"):
            subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview_dir) / "tab-search.png")],
                           check=True, timeout=10)
        key(window, "Escape")
        first_terminal = wait_for_terminal()
        tab_screenshot = os.environ.get("CORVID_TAB_MODE_SCREENSHOT")
        pane_screenshot = os.environ.get("CORVID_PANE_MODE_SCREENSHOT")
        editor_color = (72, 44, 99)
        tests_color = (20, 82, 102)
        if args.build or tab_screenshot:
            prepare_preview("Editor", "Editing scratch.txt", editor_color)
        if args.build:
            editor_focused = wait_for_terminal_colors(editor_color)
            assert editor_focused[1] == (28, 28, 32), editor_focused
        new_tab(window)
        second_terminal = wait_for_terminal(previous=first_terminal)
        second_tab_marker = root / "second-tab"
        write_marker(window, second_tab_marker,
                     f"second=preserved; printf %s \"$second\" > {shlex.quote(str(second_tab_marker))}")
        key(window, "ctrl+bracketright", "t", "h", "Escape")
        wait_for_terminal(expected=second_terminal)
        if args.build or tab_screenshot:
            prepare_preview("Tests", "Tests ready", tests_color)
        if args.build:
            wait_for_terminal_colors(tests_color)
            focused = writers()
            key(window, "ctrl+bracketright", "t", "h")
            wait_for_terminal_colors(editor_color)
            assert writers() == focused, "Tab preview changed the writer or input route"
            key(window, "Escape")
            wait_for_terminal_colors(tests_color)
            assert writers() == focused, "Cancelling tab preview changed the input route"
        key(window, "ctrl+bracketright", "t", "Left")
        if args.build:
            editor_preview = wait_for_terminal_colors(editor_color)
            assert editor_preview == editor_focused, (editor_preview, editor_focused)
            assert writers() == focused, "Arrow key preview changed the input route"
        if tab_screenshot:
            wait_for_terminal_colors(editor_color)
            subprocess.run(["scrot", "--overwrite", "--focused", tab_screenshot], check=True, timeout=10)
        key(window, "Return")
        wait_for_terminal(expected=first_terminal)
        if args.build:
            editor_selected = wait_for_terminal_colors(editor_color)
            assert editor_selected == editor_focused, (editor_selected, editor_focused)
        key(window, "ctrl+bracketright", "t", "Right", "Return")
        wait_for_terminal(expected=second_terminal)
        if args.build:
            order = tab_order()
            assert len(order) == 2, order
            focused = writers()
            key(window, "ctrl+bracketright", "t", "bracketleft", "Escape")
            wait_for_tab_order(order[::-1])
            assert writers() == focused, "Keyboard reorder changed the input route"

            key(window, "ctrl+bracketright", "t", "Right")
            source, target, y = tab_drag_points()
            key(window, "Escape")
            subprocess.run(
                ["xdotool", "mousemove", "--window", window, str(source), str(y),
                 "mousedown", "1", "sleep", "0.1",
                 "mousemove", "--window", window, str(source + 12), str(y), "sleep", "0.1",
                 "mousemove", "--window", window, str(target), str(y), "sleep", "0.2"],
                check=True, timeout=10,
            )
            if preview := os.environ.get("CORVID_TAB_REORDER_SCREENSHOT"):
                subprocess.run(["scrot", "--overwrite", "--focused", preview], check=True, timeout=10)
            subprocess.run(["xdotool", "mouseup", "1"], check=True, timeout=10)
            wait_for_tab_order(order)
            assert writers() == focused, "Dragging a tab changed the input route"

            new_tab(window)
            added_tab = wait_for_terminal(previous=second_terminal)
            left_color = (96, 52, 20)
            right_color = (28, 74, 43)
            prepare_preview("Editor", "Editing scratch.txt", left_color)
            split_right(window)
            split = wait_for_terminal(previous=added_tab)
            prepare_preview("Logs", "Watching logs", right_color)
            wait_for_terminal_colors(left_color, right_color)
            key(window, "ctrl+bracketright", "t", "h", "Return")
            wait_for_terminal(expected=second_terminal)
            focused = writers()
            key(window, "ctrl+bracketright", "t", "Right")
            wait_for_terminal_colors(left_color, right_color)
            assert writers() == focused, "Split tab preview changed the input route"
            key(window, "Return")
            wait_for_terminal(expected=split)
            key(window, "ctrl+bracketright", "p", "h")
            if pane_screenshot:
                time.sleep(0.3)
                subprocess.run(["scrot", "--overwrite", "--focused", pane_screenshot], check=True, timeout=10)
            key(window, "Escape")
            wait_for_terminal(expected=split)
            key(window, "ctrl+bracketright", "p", "Left", "Return")
            wait_for_terminal(expected=added_tab)
            if preview := os.environ.get("CORVID_PANE_CLOSE_PREVIEW_DIR"):
                subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview) / "pane-close-before.png")],
                               check=True, timeout=10)
            key(window, "ctrl+bracketright", "p", "l", "x")
            wait_for_layout(tabs=3, panes=3)
            wait_for_terminal(expected=added_tab)
            if preview:
                subprocess.run(["scrot", "--overwrite", "--focused", str(Path(preview) / "pane-close-after.png")],
                               check=True, timeout=10)
            key(window, "ctrl+bracketright", "t", "h", "Return")
            wait_for_terminal(expected=second_terminal)
            key(window, "ctrl+bracketright", "t", "l", "x")
            wait_for_layout(tabs=2, panes=2)
            wait_for_terminal(expected=second_terminal)

            key(window, "ctrl+bracketright", "p", "d")
            split = wait_for_terminal(previous=second_terminal)
            key(window, "ctrl+bracketright", "p", "k", "Return")
            wait_for_terminal(expected=second_terminal)
            key(window, "ctrl+bracketright", "p", "j", "Return")
            wait_for_terminal(expected=split)
            key(window, "ctrl+bracketright", "p", "x")
            wait_for_layout(tabs=2, panes=2)
            wait_for_terminal(expected=second_terminal)
        key(window, "ctrl+bracketright", "bracketleft")
        wait_for_terminal(expected=first_terminal)
        selected_marker = root / "selected-tab"
        write_marker(window, selected_marker, f"printf %s \"$kept\" > {shlex.quote(str(selected_marker))}")
        first_window = window
        previous = desktop
        desktop = subprocess.Popen([str(root / "corvid-desktop")], env=environment, start_new_session=True)
        window = wait_for_icon("Corvid Desktop", excluded=(window,))
        time.sleep(0.5)
        assert wait_for_writer() == retired, "A new window displaced the existing writer"

        key(window, "Escape")  # Dismiss the picker before opening the menu.
        time.sleep(0.1)
        geometry = subprocess.check_output(
            ["xdotool", "getwindowgeometry", "--shell", window], text=True, timeout=5
        )
        width = int(re.search(r"^WIDTH=(\d+)$", geometry, re.M)[1])
        subprocess.run(["xdotool", "mousemove", "--window", window, str(width - 25), "20",
                        "click", "1"], check=True, timeout=10)
        time.sleep(0.3)
        if screenshot := os.environ.get("CORVID_DESKTOP_SCREENSHOT"):
            # Capture the empty window's menu, never a user's terminal content.
            subprocess.run(["scrot", "--overwrite", "--focused", screenshot], check=True, timeout=10)
        key(window, "Return")  # New window is the first menu entry.
        extra = wait_for_icon("Corvid Desktop", excluded=(first_window, window))
        manifest = root / "state/corvid/companion/desktop-view/windows.json"

        def wait_for_saved_windows(count):
            for _ in range(80):
                if len(json.loads(manifest.read_text())["windows"]) == count:
                    return
                time.sleep(0.1)
            raise AssertionError(f"Desktop did not save {count} windows")

        wait_for_saved_windows(3)
        key(extra, "alt+F4")
        wait_for_saved_windows(2)
        command(window, "Quit Corvid Desktop")
        assert desktop.wait(timeout=15) == 0, "Desktop failed while quitting"
        assert previous.poll() is None, "Quitting one Desktop process closed another"
        assert wait_for_writer() == retired
        command(first_window, "Quit Corvid Desktop")
        assert previous.wait(timeout=15) == 0, "The original Desktop failed while quitting"
        monitor_fixture.assert_same(reader, monitor_epoch, environment)

        desktop = subprocess.Popen([str(root / "corvid-desktop")], env=environment, start_new_session=True)
        restored = wait_for_icon("Corvid Desktop")
        other = wait_for_icon("Corvid Desktop", excluded=(restored,))
        wait_for_saved_windows(2)
        current = wait_for_writer(retired)
        # Windows are allocated in manifest order on the same X connection.
        window, picker = sorted((restored, other), key=lambda value: int(value, 16))
        resumed_marker = root / "resumed"
        write_marker(window, resumed_marker, f"printf %s \"$kept\" > {shlex.quote(str(resumed_marker))}")
        assert wait_for_writer() == current
        command(window, "Settings")
        wait_for_icon("Corvid Settings")
        key(picker, "alt+F4")
        wait_for_saved_windows(1)
        key(window, "alt+F4")  # Closing the final terminal window preserves it.
        assert desktop.wait(timeout=15) == 0, "Desktop failed while closing its last window"
        wait_for_saved_windows(1)
        desktop = subprocess.Popen([str(root / "corvid-desktop")], env=environment, start_new_session=True)
        window = wait_for_icon("Corvid Desktop")
        wait_for_writer(current)
        final_marker = root / "final"
        write_marker(window, final_marker, f"printf %s \"$kept\" > {shlex.quote(str(final_marker))}")
        if args.build:
            # The build-stage test exercises the folder picker while the
            # terminal window still owns focus. The archive smoke test covers
            # package startup and the terminal and Deck integration below.
            project = root / "project folder"
            project.mkdir()
            old_terminal = wait_for_terminal()
            command(window, "New workspace")
            time.sleep(0.8)
            subprocess.run(["xdotool", "type", "--clearmodifiers", "--", "project"], check=True, timeout=10)
            time.sleep(0.5)
            key(window, "Tab")
            # The directory lookup must finish before submitting the draft.
            time.sleep(0.5)
            if screenshot := os.environ.get("CORVID_WORKSPACE_SCREENSHOT"):
                subprocess.run(["scrot", "--overwrite", "--focused", screenshot], check=True, timeout=10)
            key(window, "Return")
            wait_for_terminal(previous=old_terminal)
            workspace_marker = root / "workspace"
            cwd = shlex.quote(str(project.resolve()))
            marker = shlex.quote(str(workspace_marker))
            write_marker(window, workspace_marker, f'test "$(pwd -P)" = {cwd} && printf preserved > {marker}')

        open_deck()

        print("PASS Desktop keyboard input, Unicode clipboard paste, tab creation/switching, independent windows, new-window menu, close/quit/relaunch, shell continuity, settings, and X11 icons")
    except Exception:
        if screenshot := os.environ.get("CORVID_UI_FAILURE_SCREENSHOT"):
            try:
                subprocess.run(["scrot", "--overwrite", "--focused", screenshot],
                               check=True, timeout=10)
            except (OSError, subprocess.SubprocessError) as error:
                print(f"Could not capture fixture window: {error}", file=sys.stderr)
        raise
    finally:
        for process in [desktop, previous, daemon, manager]:
            if process is not None and process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=15)
        monitor_fixture.stop(root / "corvid", monitor_state, environment)
