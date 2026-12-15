#!/usr/bin/env python3
"""Click Agent Deck cards and verify Desktop focus on an isolated X11 display."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time

REPOSITORY = Path(__file__).resolve().parents[5]
sys.path.insert(0, str(REPOSITORY / "tests/platform/common"))
sys.path.insert(0, str(REPOSITORY / "tests/platform/linux"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "common"))
from deck_focus_fixture import agent_environment, launch_agent
from x11_harness import managed_process, openbox_session

WAIT = 15


def until(description, check):
    deadline = time.monotonic() + WAIT
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {description}")


def run(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=8, **kwargs)


def window(title):
    result = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", f"^{title}$"],
                            capture_output=True, text=True, timeout=5)
    return result.stdout.splitlines()[0] if result.returncode == 0 else None


def has_keyboard_focus(handle):
    for query in ("getactivewindow", "getwindowfocus"):
        result = run("xdotool", query, capture_output=True, text=True)
        if result.stdout.strip() != handle:
            return False
    return True


def click(handle, x, y):
    run("xdotool", "mousemove", "--window", handle, str(x), str(y), "click", "1")


def deck_pixels(frame):
    run("scrot", "--overwrite", "--focused", str(frame))
    # scrot writes a binary RGB PPM and may include a comment before its dimensions.
    header, pixels = frame.read_bytes().split(b"\n255\n", 1)
    width, _ = map(int, header.splitlines()[-1].split())
    return width, pixels


def key_colors(frame, expected):
    width, pixels = deck_pixels(frame)
    scale = width / 392
    row = round(84 * scale) * width * 3
    for index, color in enumerate(expected):
        left = round((12 + 94 * index) * scale) * 3
        right = round((102 + 94 * index) * scale) * 3
        if bytes.fromhex(color) not in pixels[row + left:row + right]:
            return False
    return True


def tooltip_color(frame, expected):
    width, pixels = deck_pixels(frame)
    scale = width / 392
    # The first key's tooltip opens at the pointer. Its status text crosses
    # the otherwise empty gap between the first two cards.
    left, right = round(98 * scale), round(108 * scale)
    color = bytes.fromhex(expected)
    for y in range(round(30 * scale), round(80 * scale)):
        for x in range(left, right):
            offset = (y * width + x) * 3
            pixel = pixels[offset:offset + 3]
            if (pixel[1] > pixel[2]) == (color[1] > color[2]) and all(
                    abs(actual - target) <= 40 for actual, target in zip(pixel, color)):
                return True
    return False


def geometry(handle):
    return dict(line.split("=", 1) for line in run(
        "xdotool", "getwindowgeometry", "--shell", handle, capture_output=True, text=True
    ).stdout.splitlines() if "=" in line)


def open_deck(desktop):
    run("xdotool", "windowactivate", "--sync", desktop)
    # Give the overlay time to process the shortcut and filter before submitting.
    run("xdotool", "key", "--clearmodifiers", "--delay", "150", "ctrl+bracketright", "question")
    run("xdotool", "type", "--clearmodifiers", "--delay", "100", "Agents")
    time.sleep(0.2)
    run("xdotool", "key", "--clearmodifiers", "Return")
    return until("Agent Deck opened from Desktop", lambda: window("Corvid Agent Deck"))


def fields(line):
    return dict(field.split("=", 1) for field in line.split() if "=" in field)


def prepare_handoff(command, runtime, schema):
    def transcode(operation, payload):
        return subprocess.check_output(
            ["protoc", "-I", schema.parent, f"--{operation}=corvid.protocol.v1.Envelope", schema.name],
            input=payload, timeout=3,
        )

    identity = fields(subprocess.check_output([*command, "control", "host"], text=True))
    version = json.dumps(
        subprocess.check_output([command[0], "--version"], text=True).strip().split()[-1]
    )
    scope = f'protocol_major: 1 host_id: "{identity["host_id"]}" server_epoch: "{identity["server_epoch"]}"'
    messages = [
        f'protocol_major: 1 request_id: "hello" hello {{ supported_major_versions: 1 required_capabilities: "daemon_handoff.v1" client_version: {version} }}',
        f'{scope} request_id: "upgrade" upgrade_daemon {{ preserve_terminals: true }}',
    ]
    payload = b"CRV1" + b"".join(
        struct.pack(">IB", len(encoded) + 1, 1) + encoded
        for encoded in (transcode("encode", message.encode()) for message in messages)
    )
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(5)
        connection.connect(str(runtime / "upgrade.sock"))
        connection.sendall(payload)
        with connection.makefile("rb") as response:
            assert response.read(4) == b"CRV1"
            replies = []
            for _ in messages:
                length, kind = struct.unpack(">IB", response.read(5))
                assert kind == 1 and length < 65536
                replies.append(transcode("decode", response.read(length - 1)))
    assert b"daemon_upgrade_ready" in replies[-1], replies[-1]
    return identity


def recover_agent_cards(daemon_stack, daemon, corvid, env, runtime, terminals, control):
    previous = {
        line.split()[0] for line in control("terminals").splitlines()
        if line and "phase=None" not in line
    }
    assert len(previous) == 2, previous
    identity = prepare_handoff([corvid, "--runtime-dir", str(runtime)], runtime,
                               REPOSITORY / "crates/corvid-protocol/proto/corvid.proto")
    assert daemon.wait(timeout=5) == 0
    managed_process(daemon_stack, [corvid, "daemon", "--autostarted"], env=env, label="corvid daemon")
    until("replacement daemon", lambda: subprocess.run(
        [corvid, "control", "ping"], env=env, capture_output=True, timeout=5
    ).returncode == 0)

    def recovered():
        host = fields(control("host"))
        if host.get("server_epoch") == identity["server_epoch"]:
            return None
        assert host["host_id"] == identity["host_id"], host
        active = [
            line for line in control("terminals").splitlines()
            if line and "phase=None" not in line
        ]
        by_terminal = {line.split()[0]: line for line in active}
        if len(by_terminal) != 2 or set(by_terminal) != set(terminals.values()):
            return None
        return by_terminal

    until("two recovered terminals after daemon handoff", recovered)


def main(build, screenshot, tooltip_screenshot, failure_screenshot):
    with ExitStack() as wm_stack:
        root = Path(wm_stack.enter_context(tempfile.TemporaryDirectory(prefix=".deck-focus-", dir=Path.home())))
        runtime = Path(wm_stack.enter_context(tempfile.TemporaryDirectory(prefix=".cvf-", dir=Path.home())))
        corvid = str(build / "corvid")
        env = dict(os.environ, HOME=str(root), CORVID_RUNTIME_DIR=str(runtime / "corvid"),
                   CORVID_VIEW_STATE_DIR=str(root / "views"), XDG_STATE_HOME=str(root / "state"),
                   XDG_CONFIG_HOME=str(root / "config"), SHELL="/bin/sh",
                   TERM="xterm-256color", XDG_RUNTIME_DIR=str(runtime))
        env = agent_environment(corvid, root, env)
        openbox_session(wm_stack, env)
        with ExitStack() as daemon_stack:
            daemon = managed_process(
                daemon_stack, [corvid, "daemon", "--autostarted"], env=env, label="corvid daemon"
            )
            until("daemon", lambda: subprocess.run(
                [corvid, "control", "ping"], env=env, capture_output=True, timeout=5
            ).returncode == 0 and daemon.poll() is None)
            def control(command):
                return run(corvid, "control", command, env=env, capture_output=True, text=True).stdout

            terminals = {}
            for name in ("second", "first"):
                launch_agent(corvid, env, root, name)

                def new_terminal():
                    seen = {
                        line.split()[0] for line in control("terminals").splitlines()
                        if line and "phase=None" not in line
                    }
                    added = seen - set(terminals.values())
                    if len(added) == 1:
                        return added.pop()

                terminals[name] = until(f"{name} fixture terminal", new_terminal)
                if name == "second":
                    time.sleep(0.05)

            with ExitStack() as app_stack:
                managed_process(app_stack, [str(build / "corvid-desktop")], env=env, label="corvid-desktop")
                desktop = until("Desktop window", lambda: window("Corvid Desktop"))

                def capture_failure(exc_type, _value, _traceback):
                    if exc_type is not None and failure_screenshot:
                        try:
                            run("scrot", "--overwrite", "--focused", failure_screenshot)
                        except (OSError, subprocess.SubprocessError) as error:
                            print(f"Could not capture fixture window: {error}")

                app_stack.push(capture_failure)

                try:
                    until(
                        "two running agents",
                        lambda: sum(
                            1 for line in control("terminals").splitlines()
                            if line and "phase=None" not in line
                        ) == 2,
                    )
                except AssertionError as error:
                    raise AssertionError(f"{error}\n{control('terminals')}") from error
                until("Desktop pane writer", lambda: "pane-writer=" in control("clients"))
                deck = open_deck(desktop)
                run("xdotool", "windowactivate", "--sync", deck)
                scale = int(geometry(deck)["WIDTH"]) / 392
                frame = root / "deck.ppm"
                blue, gray, mint = "8bb8e8", "8b8b95", "6bc48d"
                until("idle and submitted keys", lambda: key_colors(frame, (gray, blue)))

                for index, name in enumerate(("second", "first")):
                    if index == 1:
                        run("xdotool", "windowminimize", "--sync", desktop)
                        until("minimized Desktop", lambda: "Iconic" in run(
                            "xprop", "-id", desktop, "WM_STATE", capture_output=True, text=True
                        ).stdout)
                    def focus_card():
                        run("xdotool", "windowactivate", "--sync", deck)
                        click(deck, round((55 + (1 - index) * 94) * scale), round(84 * scale))
                        time.sleep(0.3)
                        return has_keyboard_focus(desktop)

                    try:
                        until(f"Desktop keyboard focus for {name}", focus_card)
                        until(f"Desktop writer for {name}'s pane", lambda: any(
                            f"terminal={terminals[name]}" in line.split() and "pane-writer=" in line
                            for line in control("clients").splitlines()
                        ))
                        # A restored window can resize the newly selected terminal. Wait for
                        # its full frame, as in the Desktop keyboard-input smoke test.
                        time.sleep(0.5)
                        token = f"deck-focus-{name}"
                        # Toolbar discovery can send Escape to the initial pane. Clear
                        # the fixture's canonical input line before typing its marker.
                        run("xdotool", "key", "--clearmodifiers", "ctrl+u")
                        run("xdotool", "type", "--delay", "20", "--clearmodifiers", token)
                        run("xdotool", "key", "Return")
                        marker = root / f"input-{name}"
                        until(f"input in {name}'s pane", lambda: marker.exists() and marker.read_text() == token)
                        run("xdotool", "windowactivate", "--sync", deck)
                        if name == "first":
                            until("open working tooltip", lambda: tooltip_color(frame, blue))
                            (root / "finish-turn").touch()
                            until("same open tooltip showing a response", lambda: tooltip_color(frame, mint))
                            if tooltip_screenshot:
                                run("scrot", "--overwrite", "--focused", str(tooltip_screenshot))
                        run("xdotool", "mousemove", "--window", deck, str(round(200 * scale)), str(round(20 * scale)))
                        colors = (gray, mint) if index == 0 else (mint, mint)
                        until(f"live prompt status for {name}", lambda: key_colors(frame, colors))
                    except AssertionError as error:
                        if screenshot:
                            run("scrot", "--overwrite", "--focused", str(screenshot))
                        markers = {path.name: path.read_text() for path in root.glob("input-*")}
                        raise AssertionError(f"{error}\n{control('clients')}\n{control('terminals')}\nFixture input: {markers!r}") from error
                if screenshot:
                    run("scrot", "--overwrite", "--focused", str(screenshot))

                recover_agent_cards(daemon_stack, daemon, corvid, env, runtime / "corvid", terminals, control)
                focused = set()
                expected_terminals = set(terminals.values())
                for slot_index in (0, 1):
                    def focus_recovered():
                        run("xdotool", "windowactivate", "--sync", deck)
                        click(deck, round((55 + slot_index * 94) * scale), round(84 * scale))
                        time.sleep(0.3)
                        if not has_keyboard_focus(desktop):
                            return None
                        for line in control("clients").splitlines():
                            if "pane-writer=" in line:
                                terminal = fields(line).get("terminal")
                                if terminal in expected_terminals and terminal not in focused:
                                    return terminal
                        return None

                    focused_terminal = until(f"Deck card {slot_index} focused a retained terminal", focus_recovered)
                    focused.add(focused_terminal)
                assert focused == expected_terminals, (focused, terminals)
                print("PASS Deck followed live prompts and focused both retained agents after daemon handoff")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--screenshot", type=Path)
    parser.add_argument("--tooltip-screenshot", type=Path)
    parser.add_argument("--failure-screenshot", type=Path)
    args = parser.parse_args()
    main(args.build.resolve(), args.screenshot, args.tooltip_screenshot, args.failure_screenshot)
