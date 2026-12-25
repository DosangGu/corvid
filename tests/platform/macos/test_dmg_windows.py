#!/usr/bin/env python3
"""Check the DMG, nested apps, Mach-O payloads, and real Desktop and Agent Deck windows."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import time

PLATFORM_DIR = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(PLATFORM_DIR), str(PLATFORM_DIR / "common"), str(PLATFORM_DIR.parents[1] / "deploy")]
from macos.driver import Desktop
from package import MACOS, RUNTIME_TARGETS, WINDOWS_TARGETS, digest
from scenario import open_deck_from_desktop, terminate_process_tree, wait_for


def run(*arguments):
    return subprocess.check_output([str(arg) for arg in arguments], text=True, timeout=60)


def attach_dmg(dmg, mount):
    arguments = ["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", mount, dmg]
    for attempt in range(3):
        result = subprocess.run(arguments, text=True, capture_output=True, timeout=60)
        if result.stderr:
            print(result.stderr, end="", file=sys.stderr, flush=True)
        if result.returncode == 0:
            return
        transient = "hdiutil: attach failed - Resource temporarily unavailable"
        if attempt == 2 or transient not in result.stderr.splitlines():
            result.check_returncode()
        delay = 5 * (attempt + 1)
        print(f"Retrying DMG attach in {delay}s (attempt {attempt + 2}/3)",
              file=sys.stderr, flush=True)
        time.sleep(delay)


def detach_dmg(mount):
    for attempt in range(5):
        result = subprocess.run(["hdiutil", "detach", str(mount)],
                                text=True, capture_output=True, timeout=60)
        if result.returncode == 0:
            return
        if result.stderr:
            print(result.stderr, end="", file=sys.stderr, flush=True)
        if attempt < 4:
            delay = attempt + 1
            print(f"Retrying DMG detach in {delay}s (attempt {attempt + 2}/5)",
                  file=sys.stderr, flush=True)
            time.sleep(delay)
    print("Forcing DMG detach", file=sys.stderr, flush=True)
    force = subprocess.run(["hdiutil", "detach", "-force", str(mount)],
                           text=True, capture_output=True, timeout=60)
    if force.stderr:
        print(force.stderr, end="", file=sys.stderr, flush=True)
    force.check_returncode()


@contextmanager
def running(arguments, environment, log):
    process = subprocess.Popen(arguments, stdout=log, stderr=log, env=environment,
                               start_new_session=True)
    try:
        yield process
    finally:
        terminate_process_tree(process.pid, process=process, timeout=15.0)


def compile_panel_query(directory):
    source = directory / "panel.swift"
    source.write_text('''import AppKit
import CoreGraphics
let pid = Int(CommandLine.arguments[1])!
let windows = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]] ?? []
for window in windows where (window[kCGWindowOwnerPID as String] as? Int) == pid {
    if (window[kCGWindowLayer as String] as? Int) == NSWindow.Level.popUpMenu.rawValue {
        let id = window[kCGWindowNumber as String] as! Int
        let bounds = CGRect(dictionaryRepresentation: window[kCGWindowBounds as String] as! CFDictionary)!
        // Quartz Y increases downwards from the primary display's top edge.
        let primaryTop = NSScreen.screens.first!.frame.maxY
        let center = CGPoint(x: bounds.midX, y: primaryTop - bounds.midY)
        let screen = NSScreen.screens.first { $0.frame.contains(center) }!
        let offset = bounds.minY - (primaryTop - screen.visibleFrame.maxY)
        print(id, offset, bounds.height)
    }
}
''')
    query = directory / "panel"
    run("swiftc", source, "-o", query)
    return query


def check_window(binaries, directory, environment, log):
    query = compile_panel_query(directory)
    ui = Desktop(directory)
    runtime = directory / "r"
    # Own the daemon explicitly so unmounting cannot leave a running DMG executable.
    with running([binaries / "corvid", "--runtime-dir", runtime, "daemon",
                  "--state-dir", directory / "daemon"], environment, log) as daemon:
        for _ in range(80):
            ping = subprocess.run([binaries / "corvid", "--runtime-dir", runtime, "control", "ping"],
                                  capture_output=True, timeout=10, env=environment)
            if ping.returncode == 0:
                break
            if daemon.poll() is not None:
                log.seek(0)
                raise AssertionError(log.read())
            time.sleep(0.1)
        else:
            raise AssertionError("Packaged daemon did not answer ping")
        with running([binaries / "corvid-desktop", "--state-dir", directory / "state"],
                     environment, log) as desktop:
            window = wait_for("Desktop window", lambda: ui.window(desktop.pid), desktop)
            if screenshot := os.environ.get("CORVID_DESKTOP_MACOS_SCREENSHOT"):
                subprocess.run(["screencapture", "-x", "-l", window[1], screenshot],
                               timeout=10, check=False)
            deck = binaries.parent / "Helpers/Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck"
            with ui.ascii_input_source():
                deck_window = open_deck_from_desktop(ui, desktop, window, deck_executable=deck)
            try:
                panel_id = check_panel_placement(query, int(deck_window[0]))
                if screenshot := os.environ.get("CORVID_AGENT_DECK_MACOS_SCREENSHOT"):
                    subprocess.run(["screencapture", "-x", "-l", panel_id, screenshot],
                                   timeout=10, check=False)
                    preview = Path(screenshot).with_name("agent-deck-macos-menu-bar.png")
                    subprocess.run(["screencapture", "-x", "-D", "1", preview],
                                   timeout=10, check=False)
            finally:
                terminate_process_tree(int(deck_window[0]))


def check_panel_placement(query, pid):
    for _ in range(40):
        output = run(query, pid).strip()
        if output:
            window, offset, height = output.split()
            # The default 4 × 2 mini panel reserves space for the header and cards.
            if float(height) != 220:
                time.sleep(0.1)
                continue
            assert window.isdigit(), "Agent Deck did not show a single AppKit panel"
            assert -1 <= float(offset) <= 12, f"Agent Deck is {offset} pt below the visible area's top"
            return window
        time.sleep(0.1)
    raise AssertionError("Agent Deck did not show a compact 220 pt panel")


def check(assets):
    dmg, = assets.glob(f"corvid-desktop-*-{MACOS}.dmg")
    assert dmg.with_name(dmg.name + ".sha256").read_text().split() == [digest(dmg), dmg.name]
    with tempfile.TemporaryDirectory(prefix=".cv-mac-", dir=Path.home()) as directory:
        directory = Path(directory)
        mount = directory / "volume"
        attach_dmg(dmg, mount)
        try:
            app = mount / "Corvid.app"
            assert (mount / "Applications").is_symlink()
            run("codesign", "--verify", "--deep", "--strict", app)
            info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
            assert info["LSMinimumSystemVersion"] == "15.0"
            assert info["CFBundleIdentifier"] == "org.corvid.desktop"
            binaries = app / "Contents/MacOS"
            for target in RUNTIME_TARGETS:
                runtime = app / "Contents/Resources/daemon" / target
                metadata = json.loads((runtime / "manifest.json").read_text())
                binary = runtime / ("corvid.exe" if target in WINDOWS_TARGETS else "corvid")
                assert metadata["sha256"] == digest(binary)
            deck = app / "Contents/Helpers/Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck"
            for binary in [binaries / "corvid", binaries / "corvid-desktop", deck]:
                assert run("lipo", "-archs", binary).strip() == "arm64"
                run(binary, "--help")
            build_info = dict(line.split() for line in run("vtool", "-show-build", deck).splitlines()
                              if line.strip().startswith(("minos ", "sdk ")))
            assert build_info["minos"] == "15.0", build_info
            # The built-in panel uses the AppKit glass API starting in SDK 26.
            assert int(build_info["sdk"].split(".")[0]) >= 26, build_info
            environment = dict(os.environ, HOME=str(directory), CORVID_RUNTIME_DIR=str(directory / "r"),
                               CORVID_VIEW_STATE_DIR=str(directory / "views"))
            with (directory / "desktop.log").open("w+") as log:
                check_window(binaries, directory, environment, log)
        finally:
            detach_dmg(mount)
    print("PASS macOS: DMG, signatures, architecture, bundled runtimes, Desktop window, hosted Agent Deck")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--assets", type=Path, required=True)
    check(parser.parse_args().assets.resolve())
