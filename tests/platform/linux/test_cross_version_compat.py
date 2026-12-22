#!/usr/bin/env python3
"""Exercise live cross-version compatibility and handoff against a published baseline daemon."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[3]
COMMON_DIR = Path(__file__).resolve().parents[1] / "common"
if str(COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(COMMON_DIR))

from pty_interactive import OuterTerminal

REPO = "DosangGu/corvid"
SESSION_RS = ROOT / "crates/corvid-protocol/src/framing/session.rs"


def linux_musl_target():
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        return "x86_64-unknown-linux-musl"
    if machine in ("aarch64", "arm64"):
        return "aarch64-unknown-linux-musl"
    raise RuntimeError(f"Unsupported architecture: {machine}")


def read_min_compatible_daemon_version():
    text = SESSION_RS.read_text(encoding="utf-8")
    match = re.search(
        r'pub const MIN_COMPATIBLE_DAEMON_VERSION:\s*&str\s*=\s*"([^"]+)";',
        text,
    )
    if not match:
        raise RuntimeError(f"Could not find MIN_COMPATIBLE_DAEMON_VERSION in {SESSION_RS}")
    return match.group(1)


def github_headers():
    headers = {"User-Agent": "corvid-ci-compat-test"}
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return headers


def fetch_bytes(url):
    req = urllib.request.Request(url, headers=github_headers())
    with urllib.request.urlopen(req, timeout=30) as response:
        return response.read()


def latest_published_version():
    payload = json.loads(
        fetch_bytes(f"https://api.github.com/repos/{REPO}/releases/latest").decode("utf-8")
    )
    tag = payload["tag_name"]
    return tag[1:] if tag.startswith("v") else tag


def download_verified_daemon(version, target, dest_path):
    asset_name = f"corvidd-{version}-{target}"
    base = f"https://github.com/{REPO}/releases/download/v{version}"
    manifest = json.loads(fetch_bytes(f"{base}/release-manifest.json").decode("utf-8"))
    assets = manifest.get("assets", [])
    expected = next((item for item in assets if item.get("name") == asset_name), None)
    if expected is None:
        raise RuntimeError(f"Asset {asset_name} not found in v{version} release-manifest.json")

    data = fetch_bytes(f"{base}/{asset_name}")
    if len(data) != expected["size"]:
        raise RuntimeError(
            f"Size mismatch for {asset_name}: got {len(data)}, expected {expected['size']}"
        )
    digest = hashlib.sha256(data).hexdigest()
    if digest != expected["sha256"]:
        raise RuntimeError(
            f"SHA-256 mismatch for {asset_name}: got {digest}, expected {expected['sha256']}"
        )
    dest_path.write_bytes(data)
    dest_path.chmod(0o700)


def parse_kv(output):
    values = {}
    for line in output.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            values[key.strip()] = value.strip()
    return values


def wait_for_ping(corvid_bin, env, process=None):
    deadline = time.monotonic() + 15
    last_err = ""
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise AssertionError(f"Baseline daemon exited early with code {process.returncode}")
        probe = subprocess.run(
            [str(corvid_bin), "control", "ping"],
            env=env,
            capture_output=True,
            text=True,
            timeout=3,
        )
        if probe.returncode == 0:
            return
        last_err = probe.stderr.strip() or probe.stdout.strip()
        time.sleep(0.1)
    raise AssertionError(f"Daemon did not respond to ping within 15s: {last_err}")


def cleanup_runtime_processes(runtime_dir):
    needle = str(runtime_dir).encode("utf-8")
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == os.getpid():
            continue
        try:
            cmdline = (entry / "cmdline").read_bytes()
        except OSError:
            continue
        if needle in cmdline:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def run_compatible_mode(corvid_bin, current_daemon, baseline_daemon, runtime, state, env):
    daemon_proc = subprocess.Popen(
        [
            str(baseline_daemon),
            "daemon",
            "--autostarted",
            "--runtime-dir",
            str(runtime),
            "--state-dir",
            str(state),
        ],
        env=env,
        start_new_session=True,
    )
    wait_for_ping(corvid_bin, env, daemon_proc)

    initial_host = parse_kv(
        subprocess.check_output([str(corvid_bin), "control", "host"], env=env, text=True, timeout=5)
    )
    assert initial_host.get("host_id") and initial_host.get("server_epoch"), initial_host

    with OuterTerminal(
        [
            str(corvid_bin),
            "attach",
            "--new",
            "--",
            "sh",
            "-c",
            "printf '\\033]9;compat-smoke\\007COMPAT-READY\\n'; sleep 60",
        ],
        env=env,
    ) as outer:
        outer.expect(rb"COMPAT-READY")
        outer.send(b"\x1dd")
        outer.wait(0)

    list_out = subprocess.check_output([str(corvid_bin), "list"], env=env, text=True, timeout=5)
    assert list_out.strip(), "corvid list returned empty output"

    snapshot_out = subprocess.check_output(
        [str(corvid_bin), "control", "snapshot"], env=env, text=True, timeout=5
    )
    snapshot = parse_kv(snapshot_out)
    assert snapshot.get("host_id") == initial_host["host_id"], snapshot_out
    assert snapshot.get("workspaces") == "1", snapshot_out
    assert snapshot.get("terminals") == "1", snapshot_out

    terminals_out = subprocess.check_output(
        [str(corvid_bin), "control", "terminals"], env=env, text=True, timeout=5
    )
    assert terminals_out.strip(), "corvid control terminals returned empty output"

    upgrade_env = dict(env, CORVID_DAEMON=str(current_daemon))
    upgrade = subprocess.run(
        [str(corvid_bin), "upgrade"],
        env=upgrade_env,
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert upgrade.returncode == 0, (upgrade.returncode, upgrade.stdout, upgrade.stderr)
    assert "Upgraded the Corvid daemon" in upgrade.stdout, upgrade.stdout

    wait_for_ping(corvid_bin, upgrade_env)
    upgraded_host = parse_kv(
        subprocess.check_output(
            [str(corvid_bin), "control", "host"], env=upgrade_env, text=True, timeout=5
        )
    )
    assert upgraded_host.get("host_id") == initial_host["host_id"], (initial_host, upgraded_host)
    assert upgraded_host.get("server_epoch") != initial_host["server_epoch"], (
        initial_host,
        upgraded_host,
    )

    post_snapshot = parse_kv(
        subprocess.check_output(
            [str(corvid_bin), "control", "snapshot"], env=upgrade_env, text=True, timeout=5
        )
    )
    assert post_snapshot.get("workspaces") == "1", post_snapshot
    assert post_snapshot.get("terminals") == "1", post_snapshot

    with OuterTerminal([str(corvid_bin), "attach"], env=upgrade_env) as outer:
        outer.expect(rb"COMPAT-READY")
        outer.send(b"\x1dd")
        outer.wait(0)


def run_incompatible_floor_mode(corvid_bin, current_daemon, older_daemon, runtime, state, env):
    daemon_proc = subprocess.Popen(
        [
            str(older_daemon),
            "daemon",
            "--autostarted",
            "--runtime-dir",
            str(runtime),
            "--state-dir",
            str(state),
        ],
        env=env,
        start_new_session=True,
    )
    wait_for_ping(corvid_bin, env, daemon_proc)

    initial_host = parse_kv(
        subprocess.check_output([str(corvid_bin), "control", "host"], env=env, text=True, timeout=5)
    )
    snapshot = subprocess.run(
        [str(corvid_bin), "control", "snapshot"],
        env=env,
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert snapshot.returncode != 0, "Expected IncompatibleVersion rejection for older daemon"
    assert (
        "IncompatibleVersion" in snapshot.stderr
        or "below the minimum compatible version" in snapshot.stderr
    ), snapshot.stderr
    assert "ResyncRequired" not in snapshot.stderr, snapshot.stderr

    upgrade_env = dict(env, CORVID_DAEMON=str(current_daemon))
    upgrade = subprocess.run(
        [str(corvid_bin), "upgrade"],
        env=upgrade_env,
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert upgrade.returncode == 0, (upgrade.returncode, upgrade.stdout, upgrade.stderr)

    wait_for_ping(corvid_bin, upgrade_env)
    upgraded_host = parse_kv(
        subprocess.check_output(
            [str(corvid_bin), "control", "host"], env=upgrade_env, text=True, timeout=5
        )
    )
    assert upgraded_host.get("host_id") == initial_host["host_id"]
    assert upgraded_host.get("server_epoch") != initial_host["server_epoch"]

    post_snapshot = subprocess.run(
        [str(corvid_bin), "control", "snapshot"],
        env=upgrade_env,
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert post_snapshot.returncode == 0, post_snapshot.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--baseline-daemon", type=Path)
    parser.add_argument("--baseline-version")
    args = parser.parse_args()

    build = args.build.resolve(strict=True)
    corvid_bin = build / "corvid"
    current_daemon = build / "corvidd"
    assert corvid_bin.is_file(), f"Missing {corvid_bin}"
    assert current_daemon.is_file(), f"Missing {current_daemon}"

    with tempfile.TemporaryDirectory(prefix="corvid-compat-", dir=Path.home()) as tmp:
        root = Path(tmp)
        root.chmod(0o700)
        runtime = root / "runtime"
        state = root / "state"
        views = root / "views"
        home = root / "home"
        for directory in (runtime, state, views, home):
            directory.mkdir(mode=0o700)

        env = os.environ | {
            "HOME": str(home),
            "CORVID_RUNTIME_DIR": str(runtime),
            "XDG_STATE_HOME": str(state),
            "CORVID_VIEW_STATE_DIR": str(views),
        }

        try:
            if args.baseline_daemon is not None:
                baseline_daemon = args.baseline_daemon.resolve(strict=True)
                env["CORVID_DAEMON"] = str(baseline_daemon)
                run_compatible_mode(corvid_bin, current_daemon, baseline_daemon, runtime, state, env)
                print("Cross-version compatibility test passed (explicit baseline binary).")
                return

            target = linux_musl_target()
            min_version = args.baseline_version or read_min_compatible_daemon_version()
            baseline_daemon = root / f"corvidd-{min_version}"
            try:
                download_verified_daemon(min_version, target, baseline_daemon)
                env["CORVID_DAEMON"] = str(baseline_daemon)
                run_compatible_mode(corvid_bin, current_daemon, baseline_daemon, runtime, state, env)
                print(f"Cross-version compatibility test passed against v{min_version}.")
            except urllib.error.HTTPError as error:
                if error.code != 404 or args.baseline_version is not None:
                    raise
                latest = latest_published_version()
                older_daemon = root / f"corvidd-{latest}"
                download_verified_daemon(latest, target, older_daemon)
                env["CORVID_DAEMON"] = str(older_daemon)
                run_incompatible_floor_mode(
                    corvid_bin, current_daemon, older_daemon, runtime, state, env
                )
                print(
                    f"Cross-version compatibility test passed (v{min_version} unreleased; verified IncompatibleVersion + upgrade from v{latest})."
                )
        finally:
            cleanup_runtime_processes(runtime)


if __name__ == "__main__":
    main()
