#!/usr/bin/env python3
"""Verify published macOS installs and their original Dock references after an update."""

import argparse
import fcntl
from contextlib import contextmanager, nullcontext
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "deploy"))
from macos_package import build_relaunch_helper, plist, sign
from package import digest

CLI = "Contents/MacOS/corvid"
BUNDLE = "org.corvid.desktop"


def run(*args, **kwargs):
    return subprocess.check_output([str(arg) for arg in args], text=True, timeout=120, **kwargs).strip()


def launch_dock_tile(dock, app, alias, tile):
    run(dock, "resolve", app, alias, tile)
    check_dock_tiles(app, dock, alias, expected=1)
    script = """
on run argv
    set appName to item 1 of argv
    tell application "System Events"
        if not (exists process "Dock") then return "waiting for Dock"
        tell process "Dock"
            if not (exists list 1) then return "waiting for Dock items"
            set entries to UI elements of list 1
            repeat with entry in entries
                if name of entry is appName then
                    perform action "AXPress" of entry
                    return "pressed"
                end if
            end repeat
            repeat with entry in entries
                if name of entry is "Corvid" then
                    perform action "AXPress" of entry
                    return "pressed"
                end if
            end repeat
        end tell
    end tell
    return "missing"
end run
"""
    for _ in range(20):
        if run("/usr/bin/osascript", "-e", script, app.stem) == "pressed":
            run(dock, "running", app, alias)
            return
        time.sleep(0.3)
    raise AssertionError("Could not find Corvid's existing Dock tile")


@contextmanager
def hide_recent_dock_apps():
    # Both fixtures have Corvid's bundle name. Exclude recently launched apps
    # so AXPress only sees the pinned tiles and currently running applications.
    assert os.environ.get("GITHUB_ACTIONS") == "true"
    key = ("com.apple.dock", "show-recents")
    previous = subprocess.run(["defaults", "read", *key], capture_output=True, text=True, timeout=10)
    run("defaults", "write", *key, "-bool", "false")
    try:
        run("killall", "Dock")
        yield
    finally:
        if previous.returncode == 0:
            run("defaults", "write", *key, "-bool", "true" if previous.stdout.strip() == "1" else "false")
        else:
            run("defaults", "delete", *key)
        run("killall", "Dock")


def release_fixture(archive, directory):
    release = directory / "release"
    release.mkdir()
    version = archive.name.removeprefix("corvid-desktop-").removesuffix("-aarch64-apple-darwin.tar.gz")
    revision = run("git", "rev-parse", "HEAD")
    shutil.copyfile(ROOT / "deploy/install.sh", release / "install.sh")
    (release / archive.name).symlink_to(archive)
    files = [release / "install.sh", archive]
    (release / "release-manifest.json").write_text(json.dumps({
        "schema_version": 1, "version": version, "source_revision": revision,
        "assets": [{"name": p.name, "size": p.stat().st_size, "sha256": digest(p)} for p in files],
    }))
    (release / f"v{version}").write_text(json.dumps({
        "tag_name": f"v{version}", "draft": False, "prerelease": False,
    }))
    curl = release / "curl"
    curl.write_text(f"""#!{os.path.realpath(shutil.which('python3'))}
import pathlib, shutil, sys
root = pathlib.Path(__file__).parent
shutil.copyfile(root / sys.argv[-1].rsplit("/", 1)[1], sys.argv[sys.argv.index("--output") + 1])
""")
    curl.chmod(0o755)
    fixture_home = directory / "install-home"
    fixture_home.mkdir()
    env = dict(os.environ, HOME=str(fixture_home), PATH=f"{release}:{os.environ['PATH']}")
    return version, revision, fixture_home, env


def run_update(app, release):
    version, _, _, env = release
    return subprocess.run([app / CLI, "update", "--version", version], env=env,
                          capture_output=True, text=True, timeout=120)


def update(app, release):
    version, revision, fixture_home, _ = release
    result = run_update(app, release)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not (fixture_home / "Applications/Corvid.app").exists(), result.stdout
    metadata = json.loads((app / "Contents/Resources/package.json").read_text())
    assert metadata["source_revision"] == revision and metadata["version"] == version
    assert run(app / CLI, "--version") == f"corvid {version}"
    return version


def handoff_with_launch_error(dock, app, *args):
    executable = app / "Contents/MacOS/corvid-desktop"
    held = app.parent / "held-desktop"
    log = app.parent / "interrupted-launch.log"
    if log.exists():
        log.unlink()
    env = dict(os.environ, CORVID_RELAUNCH_NO_ALERT="1")
    try:
        result = subprocess.run(
            [str(dock), "handoff-with-launch-error", f"--relaunch-stderr={log}", str(app), *(str(a) for a in args)],
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        if result.returncode != 0:
            relaunch_log = log.read_text(errors="replace") if log.exists() else "<missing>"
            inspect = subprocess.run(
                [str(dock), "inspect", str(app), str(args[0])],
                capture_output=True,
                text=True,
                timeout=30,
            )
            raise AssertionError(
                f"dock-test handoff-with-launch-error failed (rc={result.returncode}):\n"
                f"dock-test stderr:\n{result.stderr}\n"
                f"relaunch stderr:\n{relaunch_log}\n"
                f"inspect:\n{inspect.stdout}{inspect.stderr}"
            )
        previous_pid = result.stdout.strip()
        deadline = time.monotonic() + 10
        while not log.exists() or b"Retrying Desktop launch:" not in log.read_bytes():
            if time.monotonic() >= deadline:
                relaunch_log = log.read_text(errors="replace") if log.exists() else "<missing>"
                raise AssertionError(f"No launch retry after the failed open: {relaunch_log}")
            time.sleep(0.05)
        return previous_pid
    finally:
        if held.exists():
            held.rename(executable)


def check_running_relaunch(app, directory, dock, alias, entry, *, fail_first_open=False):
    state = directory / f"restored windows {Path(entry).name}"
    window = str(uuid.uuid4())
    view = state / "desktop-view"
    view.mkdir(parents=True, mode=0o700)
    registry = view / "windows.json"
    registry.write_text(json.dumps({"schema_version": 1, "windows": [window]}))
    registry.chmod(0o600)
    with tempfile.TemporaryDirectory(prefix="corvid-desktop-ready-") as handoff:
        args = (alias, entry, handoff, "--state-dir", state, "--restore-window", window)
        if fail_first_open:
            previous_pid = handoff_with_launch_error(dock, app, *args)
        else:
            previous_pid = run(dock, "handoff", app, *args)
        replacement_pid = run(dock, "running", app, alias, previous_pid)
        lease = state / "desktop-view" / "windows" / window / "startup.lock"
        for _ in range(200):
            if lease.exists():
                with lease.open("rb") as opened:
                    try:
                        fcntl.flock(opened, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        current_pid = run(dock, "running", app, alias, previous_pid)
                        assert current_pid == replacement_pid, (
                            f"Desktop PID changed from {replacement_pid} to {current_pid} "
                            f"while restoring window {window}"
                        )
                        return
            time.sleep(0.05)
        raise AssertionError(f"The relaunched Desktop did not reclaim window {window}")


def read_dock_entries():
    script = """
set dockEntries to {}
tell application "System Events"
    if not (exists process "Dock") then return "waiting for Dock"
    tell process "Dock"
        if not (exists list 1) then return "waiting for Dock"
        repeat with entry in UI elements of list 1
            set itemName to name of entry as text
            set itemAddress to ""
            set itemRole to ""
            set itemDescription to ""
            try
                set itemAddress to value of attribute "AXURL" of entry as text
            end try
            try
                set itemRole to value of attribute "AXSubrole" of entry as text
                set itemDescription to description of entry as text
            end try
            set end of dockEntries to itemName & tab & itemAddress & tab & itemRole & tab & itemDescription
        end repeat
    end tell
end tell
if dockEntries is {} then return "waiting for Dock"
set AppleScript's text item delimiters to linefeed
return dockEntries as text
"""
    return run("/usr/bin/osascript", "-e", script).splitlines()


def partition_dock_matches(entries, app):
    fixture_matches = []
    corvid_matches = []
    for entry in entries:
        name, _, details = entry.partition("\t")
        address, _, _ = details.partition("\t")
        url = urlsplit(address)
        if url.scheme == "file" and url.netloc in ("", "localhost"):
            if Path(unquote(url.path)).resolve().is_relative_to(app):
                fixture_matches.append(entry)
            elif name == "Corvid":
                corvid_matches.append(entry)
        elif name == app.stem:
            fixture_matches.append(entry)
        elif name == "Corvid":
            corvid_matches.append(entry)
    return fixture_matches, corvid_matches


def check_dock_tiles(app, dock, alias, *, expected, baseline_corvid=0):
    app = app.resolve()
    deadline = time.monotonic() + 10
    previous = None
    while True:
        entries = read_dock_entries()
        if entries != ["waiting for Dock"]:
            fixture_matches, corvid_matches = partition_dock_matches(entries, app)
            observed = (fixture_matches, corvid_matches)
            # The Dock updates independently of the application's startup receipt.
            # Require the same fixture and Corvid item counts on consecutive observations.
            if (
                len(fixture_matches) == expected
                and len(corvid_matches) == baseline_corvid
                and observed == previous
            ):
                return
            previous = observed
        else:
            fixture_matches = []
            corvid_matches = []
            previous = None
        if time.monotonic() >= deadline:
            related = run(dock, "inspect", app, alias)
            raise AssertionError(
                f"Expected {expected} fixture Dock items and {baseline_corvid} pre-existing "
                f"Corvid Dock items for {app}, found fixture={fixture_matches!r}, "
                f"corvid={corvid_matches!r}; Dock entries: {entries!r}\n{related}"
            )
        time.sleep(0.25)


def measure_baseline_corvid_tiles(app):
    app = app.resolve()
    deadline = time.monotonic() + 10
    while True:
        entries = read_dock_entries()
        if entries != ["waiting for Dock"]:
            fixture_matches, corvid_matches = partition_dock_matches(entries, app)
            if not fixture_matches:
                return len(corvid_matches)
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"Expected 0 fixture Dock items for {app} before pinning; Dock entries: {entries!r}"
            )
        time.sleep(0.25)


def check_relaunch_entries(app, directory, dock, alias, tile, *, baseline_corvid):
    entry = "Contents/Helpers/corvid-relaunch"
    print(f"Checking pinned Desktop relaunch through {entry}", flush=True)
    check_running_relaunch(app, directory, dock, alias, entry)
    run(dock, "resolve", app, alias, tile)
    check_dock_tiles(app, dock, alias, expected=1, baseline_corvid=baseline_corvid)
    print(f"PASS {entry} restored the pinned Desktop with one Dock item")


def check_pinned_relaunch(binary):
    # Only change the Dock on a disposable, logged-in macOS runner.
    assert os.environ.get("GITHUB_ACTIONS") == "true"
    with tempfile.TemporaryDirectory(prefix=".cv-relaunch-", dir=Path.home()) as temp:
        directory = Path(temp).resolve()
        app = directory / "Corvid Relaunch Fixture.app"
        gui = app / "Contents/MacOS/corvid-desktop"
        gui.parent.mkdir(parents=True)
        shutil.copy2(binary, gui)
        plist(app, app.stem, gui.name, "org.corvid.test.relaunch", "1.0")
        build_relaunch_helper(app)
        sign(app)
        alias = directory / "bookmark"
        dock = directory / "dock-test"
        run("swiftc", Path(__file__).with_name("macos_dock_fixture.swift"), "-o", dock)
        baseline_corvid = measure_baseline_corvid_tiles(app)
        check_dock_tiles(app, dock, alias, expected=0, baseline_corvid=baseline_corvid)
        tile = run(dock, "pin", app, alias)
        try:
            launch_dock_tile(dock, app, alias, tile)
            check_running_relaunch(app, directory, dock, alias, "Contents/Helpers/corvid-relaunch",
                                   fail_first_open=True)
            check_dock_tiles(app, dock, alias, expected=1, baseline_corvid=baseline_corvid)
            print("PASS restored the original window after Launch Services rejected the first open")
            for attempt in range(1, 4):
                print(f"Checking pinned Desktop relaunches ({attempt}/3)", flush=True)
                iteration = directory / f"relaunch-{attempt}"
                check_relaunch_entries(app, iteration, dock, alias, tile,
                                       baseline_corvid=baseline_corvid)
        finally:
            run(dock, "remove", app, alias, tile)


def check_protected_bundle(app, archive, directory):
    stage = directory / "protected-update"
    stage.mkdir()
    with tarfile.open(archive) as package:
        package.extractall(stage, filter="data")
    incoming = stage / "Corvid.app"
    expected = digest(app / "Contents/Resources/package.json")
    result = subprocess.run(["codesign", "--display", "--verbose=4", incoming],
                            capture_output=True, text=True, check=True, timeout=30)
    cdhash, = [line.removeprefix("CDHash=") for line in result.stderr.splitlines()
               if line.startswith("CDHash=")]
    before = app.stat().st_ino
    run("sudo", "-n", "/usr/sbin/chown", "root:wheel", app)
    run("sudo", "-n", "/bin/chmod", "755", app)
    assert not os.access(app, os.W_OK), "fixture must require administrator write access"
    script = ROOT / "crates/corvid-update/src/macos_authorized_install.sh"
    # Hosted runners have passwordless sudo. Exercise the exact authorized
    # filesystem transaction without driving or filling the system auth panel.
    run("sudo", "-n", "/bin/sh", script, app, incoming, expected, cdhash)
    assert app.stat().st_ino == before
    assert digest(app / "Contents/Resources/package.json") == digest(incoming / "Contents/Resources/package.json")
    for root, dirs, files in os.walk(app / "Contents", followlinks=False):
        root_path = Path(root)
        for name in [*dirs, *files]:
            entry = root_path / name
            if entry.is_symlink():
                continue
            info = entry.lstat()
            assert info.st_uid == 0, f"expected root ownership on {entry}, got uid {info.st_uid}"
            assert info.st_mode & 0o022 == 0, f"expected no group/other write bits on {entry}: {oct(info.st_mode)}"
            assert not os.access(entry, os.W_OK), f"expected non-writable entry for staging user: {entry}"
    run("codesign", "--verify", "--deep", "--strict", app)
    print("PASS authorized replacement of an administrator-owned Corvid.app")


def check(dmg, archive):
    # Pin an isolated copy in the disposable macOS runner's real Dock.
    assert os.environ.get("GITHUB_ACTIONS") == "true"
    with (
        tempfile.TemporaryDirectory(prefix=".cv-dock-", dir=Path.home()) as temp,
        tempfile.TemporaryDirectory(prefix="Corvid Dock Fixture ", dir="/Applications") as installed,
    ):
        directory = Path(temp).resolve()
        mount = directory / "volume"
        release = release_fixture(archive, directory)
        # Match the installed basename and the bundle's display name while
        # keeping the test independent of any real installation.
        app = Path(installed) / "Corvid.app"
        protected = app.with_name("Protected Corvid.app")
        dock = directory / "dock-test"
        alias = directory / "Corvid bookmark"
        run("swiftc", Path(__file__).with_name("macos_dock_fixture.swift"), "-o", dock)
        run("hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", mount, dmg)
        try:
            read_only = run_update(mount / "Corvid.app", release)
            assert read_only.returncode != 0
            assert "Copy Corvid.app from the disk image" in read_only.stderr, read_only.stderr
            run("ditto", mount / "Corvid.app", app)
            run("ditto", mount / "Corvid.app", protected)
        finally:
            run("hdiutil", "detach", mount)
        tile = None
        try:
            old = run(app / CLI, "--version")
            original_inode = app.stat().st_ino
            check_dock_tiles(app, dock, alias, expected=0)
            tile = run(dock, "pin", app, alias)
            launch_dock_tile(dock, app, alias, tile)
            run(dock, "quit", app, alias, tile)
            new = update(app, release)
            assert app.stat().st_ino == original_inode, "Dock's original app directory was replaced"
            run("codesign", "--verify", "--deep", "--strict", app)
            launch_dock_tile(dock, app, alias, tile)
            check_relaunch_entries(app, directory, dock, alias, tile)
            assert f"corvid {new}" != old, "the test needs a newer version than the published DMG"
            print(f"PASS {old} -> corvid {new}; opened the original Dock tile {tile}")
            check_protected_bundle(protected, archive, directory)
        finally:
            if tile:
                run(dock, "remove", app, alias, tile)
            if app.is_dir():
                shutil.rmtree(app)
            if protected.is_dir():
                run("sudo", "-n", "/bin/rm", "-rf", protected)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--previous-dmg", type=Path)
    parser.add_argument("--archive", type=Path)
    parser.add_argument("--relaunch-binary", type=Path)
    args = parser.parse_args()
    if args.relaunch_binary:
        check_pinned_relaunch(args.relaunch_binary)
        raise SystemExit(0)
    if not args.archive or not args.previous_dmg:
        parser.error("provide --previous-dmg and --archive, or --relaunch-binary")
    archive = args.archive.resolve()
    live_dock = os.environ.get("GITHUB_ACTIONS") == "true"
    with hide_recent_dock_apps() if live_dock else nullcontext():
        check(args.previous_dmg.resolve(), archive)
