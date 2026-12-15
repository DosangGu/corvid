#!/usr/bin/env python3
"""Open Desktop-hosted Agent Deck under an isolated X11 display."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = Path(__file__).resolve().parents[5]
sys.path.insert(0, str(ROOT / "tests/platform/common"))
sys.path.insert(0, str(ROOT / "tests/platform/linux"))
from x11_harness import managed_process, openbox_session

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("assets", type=Path, nargs="?", help="directory containing the Desktop archive")
parser.add_argument("--build", type=Path, help="directory containing built Desktop and plugin binaries")
args = parser.parse_args()
if (args.assets is None) == (args.build is None):
    parser.error("provide either an assets directory or --build")

with (tempfile.TemporaryDirectory(prefix=".corvid-deck-window-", dir=Path.home()) as directory,
      tempfile.TemporaryDirectory(prefix=".cvr-", dir=Path.home()) as runtime_directory):
    root = Path(directory)
    if args.build:
        for binary in ["corvid", "corvidd", "corvid-desktop"]:
            shutil.copy2(args.build / binary, root / binary)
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
    environment = dict(os.environ, HOME=str(root), CORVID_RUNTIME_DIR=str(runtime / "corvid"),
                       CORVID_VIEW_STATE_DIR=str(root / "views"), XDG_STATE_HOME=str(root / "state"),
                       XDG_CONFIG_HOME=str(root / "config"), SHELL="/bin/sh",
                       XDG_RUNTIME_DIR=str(runtime))

    with ExitStack() as stack:
        try:
            openbox_session(stack, environment)
            daemon = managed_process(
                stack,
                [str(root / "corvid"), "daemon"],
                env=environment,
                label="corvid daemon",
            )
            for _ in range(80):
                ping = subprocess.run([str(root / "corvid"), "control", "ping"],
                                      env=environment, capture_output=True)
                if ping.returncode == 0:
                    break
                if daemon.poll() is not None:
                    raise AssertionError(f"Daemon exited with {daemon.returncode}")
                time.sleep(0.1)
            else:
                raise AssertionError("Daemon did not start")

            desktop = managed_process(
                stack,
                [str(root / "corvid-desktop")],
                env=environment,
                label="corvid-desktop",
            )
            window = None
            windows = ""
            for _ in range(240):
                if desktop.poll() is not None:
                    raise AssertionError(f"Desktop exited with {desktop.returncode}")
                windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
                matches = re.findall(r'(0x[0-9a-f]+) "Corvid Desktop"', windows)
                for candidate in matches:
                    properties = subprocess.check_output(
                        ["xprop", "-id", candidate, "WM_CLASS", "_NET_WM_ICON"], text=True,
                    )
                    if ('"Corvid.Desktop"' in properties and "_NET_WM_ICON(CARDINAL)" in properties
                            and "32 x 32" in properties and "128 x 128" in properties):
                        window = candidate
                        break
                if window:
                    break
                time.sleep(0.25)
            else:
                raise AssertionError(f"Corvid Desktop did not open with its app identity and icon:\n{windows}")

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

            print("PASS deck-window")
        except Exception:
            if screenshot := os.environ.get("CORVID_UI_FAILURE_SCREENSHOT"):
                try:
                    subprocess.run(["scrot", "--overwrite", "--focused", screenshot],
                                   check=True, timeout=10)
                except (OSError, subprocess.SubprocessError) as error:
                    print(f"Could not capture fixture window: {error}", file=sys.stderr)
            raise
