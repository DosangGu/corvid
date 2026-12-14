#!/usr/bin/env python3
"""Verify Linux Desktop Direct Local mode (no daemon) shell, split click focus, tabs, and Alt+F4 cleanup."""
import argparse
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tests/ui"))
from scenario import terminate_process_tree


def wait_pid_dead(pid, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        except PermissionError:
            return
        time.sleep(0.1)
    raise AssertionError(f"Direct PTY child pid {pid} did not exit after closing window")


def window_for_pid(pid):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        found = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
            text=True, capture_output=True, timeout=5,
        )
        if found.returncode == 0 and found.stdout.strip():
            return found.stdout.splitlines()[0]
        time.sleep(0.1)
    raise AssertionError(f"Direct Desktop window for pid {pid} did not appear")


def window_size(window):
    geometry = subprocess.check_output(["xdotool", "getwindowgeometry", "--shell", window], text=True, timeout=5)
    w = int(re.search(r"^WIDTH=(\d+)$", geometry, re.M)[1])
    h = int(re.search(r"^HEIGHT=(\d+)$", geometry, re.M)[1])
    return w, h


def key(window, *chords):
    subprocess.run(["xdotool", "windowactivate", "--sync", window], check=True, timeout=10)
    subprocess.run(["xdotool", "key", "--clearmodifiers", *chords], check=True, timeout=10)


def submit(window, command):
    subprocess.run(["xclip", "-selection", "clipboard"], input=command.encode("utf-8"), check=True, timeout=10)
    key(window, "ctrl+shift+v", "Return")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--build", type=Path)
    source.add_argument("assets", nargs="?", type=Path)
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="corvid-direct-ui-", dir=Path.home()) as tmp:
        root = Path(tmp)
        if args.build:
            desktop_bin = args.build / "corvid-desktop"
        else:
            matches = list(args.assets.glob("corvid-desktop-*-unknown-linux-gnu.tar.gz"))
            assert len(matches) == 1, matches
            pkg = root / "package"
            pkg.mkdir()
            with tarfile.open(matches[0]) as stream:
                stream.extractall(pkg)
            desktop_bin = pkg / "corvid-desktop"

        home = root / "home"
        state = root / "state"
        home.mkdir(mode=0o700)
        state.mkdir(mode=0o700)
        env = dict(
            os.environ,
            HOME=str(home),
            XDG_CONFIG_HOME=str(root / "config"),
            XDG_STATE_HOME=str(state),
            CORVID_VIEW_STATE_DIR=str(state / "view"),
            SHELL="/bin/sh",
            ENV="/dev/null",
            LC_ALL="en_US.UTF-8",
        )
        env.pop("CORVID_RUNTIME_DIR", None)

        manager = subprocess.Popen(["openbox"], env=env, start_new_session=True)
        desktop = None
        try:
            desktop = subprocess.Popen([str(desktop_bin), "--state-dir", str(state / "desktop")],
                                       env=env, start_new_session=True)
            window = window_for_pid(desktop.pid)
            w, h = window_size(window)

            p1_marker = root / "pid1"
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                key(window, "ctrl+u")
                submit(window, f'val=direct1; printf %s $$ > {shlex.quote(str(p1_marker))}')
                time.sleep(0.5)
                if p1_marker.is_file() and p1_marker.read_text().strip().isdigit():
                    pid1 = int(p1_marker.read_text().strip())
                    break
            else:
                raise AssertionError("Direct initial shell did not start")

            key(window, "ctrl+bracketright", "p", "r")
            p2_marker = root / "pid2"
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                key(window, "ctrl+u")
                submit(window, f'printf %s $$ > {shlex.quote(str(p2_marker))}')
                time.sleep(0.5)
                if p2_marker.is_file() and p2_marker.read_text().strip().isdigit():
                    pid2 = int(p2_marker.read_text().strip())
                    if pid2 != pid1:
                        break
            else:
                raise AssertionError("Direct split right pane did not start")

            subprocess.run(["xdotool", "mousemove", "--window", window, str(w // 4), str(h // 2), "click", "1"],
                           check=True, timeout=5)
            left_click = root / "left-click"
            submit(window, f'printf %s $$ > {shlex.quote(str(left_click))}')
            deadline = time.monotonic() + 8
            while not (left_click.is_file() and left_click.read_text() == str(pid1)):
                assert time.monotonic() < deadline, "Left pane click did not focus pid1"
                time.sleep(0.05)

            subprocess.run(["xdotool", "mousemove", "--window", window, str(w * 3 // 4), str(h // 2), "click", "1"],
                           check=True, timeout=5)
            right_click = root / "right-click"
            submit(window, f'printf %s $$ > {shlex.quote(str(right_click))}')
            deadline = time.monotonic() + 8
            while not (right_click.is_file() and right_click.read_text() == str(pid2)):
                assert time.monotonic() < deadline, "Right pane click did not focus pid2"
                time.sleep(0.05)

            key(window, "ctrl+bracketright", "t", "n")
            p3_marker = root / "pid3"
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                key(window, "ctrl+u")
                submit(window, f'printf %s $$ > {shlex.quote(str(p3_marker))}')
                time.sleep(0.5)
                if p3_marker.is_file() and p3_marker.read_text().strip().isdigit():
                    pid3 = int(p3_marker.read_text().strip())
                    if pid3 not in (pid1, pid2):
                        break
            else:
                raise AssertionError("Direct new tab did not start")

            key(window, "ctrl+bracketright", "t", "h", "Return")
            time.sleep(0.2)
            subprocess.run(["xdotool", "mousemove", "--window", window, str(w // 4), str(h // 2), "click", "1"],
                           check=True, timeout=5)
            retained = root / "retained"
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                key(window, "ctrl+u")
                submit(window, f'printf %s "$val" > {shlex.quote(str(retained))}')
                time.sleep(0.4)
                if retained.is_file() and retained.read_text() == "direct1":
                    break
            else:
                raise AssertionError("Direct first tab did not retain shell variable")

            key(window, "alt+F4")
            assert desktop.wait(timeout=15) == 0, "Linux Direct Desktop failed on Alt+F4"
            for child_pid in (pid1, pid2, pid3):
                wait_pid_dead(child_pid)
            print("PASS desktop-direct", flush=True)
        finally:
            if desktop is not None and desktop.poll() is None:
                terminate_process_tree(desktop.pid, process=desktop)
            if manager.poll() is None:
                os.killpg(manager.pid, signal.SIGTERM)
                manager.wait(timeout=10)


if __name__ == "__main__":
    main()
