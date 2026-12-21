#!/usr/bin/env python3
"""Check successful managed SSH connections against an older installation.

Uses real daemon/relay handshakes and a local SSH command shim. Upgrade dispatch
is verified without replacing the fixture daemon; this is not a historical
binary compatibility or network transport test.
"""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from x11_harness import openbox_session, stop_process


def verify_default_and_capture(root, environment, output):
    with ExitStack() as wm_stack:
        openbox_session(wm_stack, environment, wait_ewmh=False)
        desktop = subprocess.Popen(
            [str(root / "corvid-desktop"), "--ssh-alias", "corvid-update-test"],
            env=environment, start_new_session=True,
        )
        try:
            for _ in range(160):
                if desktop.poll() is not None:
                    raise AssertionError("Desktop exited before connecting to the remote daemon")
                windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
                match = re.search(r'(0x[0-9a-f]+) "Corvid Desktop"', windows)
                if match:
                    # Allow the SSH handshake to settle, then verify no unsolicited upgrade ran.
                    time.sleep(2)
                    assert desktop.poll() is None, "Desktop exited unexpectedly after connecting"
                    assert not (root / "upgraded.json").exists(), "Compatible daemon triggered an unsolicited upgrade"
                    assert not (root / "version-queried").exists(), "Compatible daemon triggered an unsolicited version probe"
                    subprocess.run(["xdotool", "windowactivate", "--sync", match[1]], check=True)
                    subprocess.run(["scrot", "--overwrite", "--focused", str(output)], check=True)
                    return
                time.sleep(0.1)
            raise AssertionError("Desktop window did not appear")
        finally:
            stop_process(desktop, label="corvid-desktop")


def verify(args, root, test_binary):
    build = args.build.resolve(strict=True)
    for name in ("corvid", "corvidd", "corvid-desktop", "corvid-agent-deck"):
        shutil.copy2(build / name, root / name)
    shutil.copy2(test_binary, root / "test-runner")
    current = subprocess.check_output([str(root / "corvid"), "--version"], text=True).split()[1]
    target = f"{platform.machine()}-unknown-linux-musl"
    bundle = root / "daemon" / target
    bundle.mkdir(parents=True)
    # The fixture only verifies dispatch, not remote binary execution. Release
    # qualification reuses the release corvidd binary; unstripped debug
    # binaries can exceed the 32 MiB remote bundle cap, so debug runs use a
    # synthetic payload instead.
    payload = (
        (root / "corvidd").read_bytes()
        if args.release
        else b"corvid-debug-fixture-daemon-payload\n"
    )
    (bundle / "corvid").write_bytes(payload)
    (bundle / "manifest.json").write_text(json.dumps({
        "schema_version": 1, "target": target, "version": current,
        "size": len(payload), "sha256": hashlib.sha256(payload).hexdigest(),
    }))
    (root / "bundle-file").write_text(str(bundle / "corvid"))
    (root / ".corvid").mkdir(mode=0o700)
    (root / "bin").mkdir()
    (root / "path-bin").mkdir()
    (root / "path-cli-bin").mkdir()
    (root / "installed-version").write_text("0.1.2")
    store_dir = root / "state/corvid/daemon-bin/0.1.2" / target
    store_dir.mkdir(parents=True)
    for d in (
        root / "state",
        root / "state/corvid",
        root / "state/corvid/daemon-bin",
        root / "state/corvid/daemon-bin/0.1.2",
        store_dir,
    ):
        d.chmod(0o700)
    installed = store_dir / "corvidd"
    installed.write_text(
        '#!/bin/sh\nif [ "$1" = --version ]; then\n'
        f'  touch {shlex.quote(str(root / "version-queried"))}\n'
        f'  printf "corvidd %s\\n" "$(cat {shlex.quote(str(root / "installed-version"))})"\n'
        'else\n'
        f'  exec {shlex.quote(str(root / "corvid"))} "$@"\n'
        'fi\n'
    )
    installed.chmod(0o700)
    (root / "path-bin/corvidd").symlink_to(installed)
    (root / "path-cli-bin/corvid").symlink_to(installed)
    shim = root / "bin/ssh"
    shim.write_text(
        '#!/usr/bin/python3\n'
        'import hashlib, json, os, pathlib, shlex, sys\n'
        f'root = pathlib.Path({str(root)!r})\n'
        'command = sys.argv[-1]\n'
        'args = shlex.split(command)\n'
        'if len(args) > 4 and args[3:5] == ["corvid-ssh", "upgrade"]:\n'
        '    size, digest = sys.stdin.buffer.readline().split()\n'
        '    payload = sys.stdin.buffer.read(int(size))\n'
        '    verified = len(payload) == int(size) and hashlib.sha256(payload).hexdigest() == digest.decode()\n'
        '    assert verified\n'
        '    (root / "upgraded.json").write_text(json.dumps({"target_version": args[5], '
        '"previous_version": args[6], "expected_host": args[7], "verified_payload": verified}))\n'
        f'    (root / "installed-version").write_text({current!r})\n'
        '    sys.exit(0)\n'
        'os.environ["PATH"] = "/usr/bin:/bin"\n'
        'if (root / "path-installation").exists():\n'
        '    os.environ["PATH"] = str(root / "path-bin") + ":" + os.environ["PATH"]\n'
        'elif (root / "path-cli-installation").exists():\n'
        '    os.environ["PATH"] = str(root / "path-cli-bin") + ":" + os.environ["PATH"]\n'
        '    os.environ["XDG_STATE_HOME"] = str(root / "empty-state")\n'
        'os.execv("/bin/sh", ["sh", "-c", command])\n'
    )
    shim.chmod(0o700)
    environment = os.environ | {
        "HOME": str(root), "CORVID_RUNTIME_DIR": str(root / "r"),
        "CORVID_VIEW_STATE_DIR": str(root / "views"), "XDG_STATE_HOME": str(root / "state"),
        "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
        "CORVID_REMOTE_UPDATE_FIXTURE": str(root),
    }
    daemon = None
    try:
        daemon = subprocess.Popen(
            [str(root / "corvid"), "daemon", "--autostarted"],
            env=environment, start_new_session=True,
        )
        for _ in range(100):
            if daemon.poll() is not None:
                raise AssertionError("Fixture daemon exited")
            result = subprocess.run(
                [str(root / "corvid"), "control", "ping"], env=environment,
                capture_output=True, timeout=5,
            )
            if result.returncode == 0:
                break
            time.sleep(0.1)
        else:
            raise AssertionError("Fixture daemon did not start")
        if args.screenshot:
            verify_default_and_capture(root, environment, args.screenshot.resolve())
        subprocess.run(
            [str(root / "test-runner"), "--ignored", "--exact", "--nocapture",
             "connection::remote_bootstrap::tests::connected_managed_installations_offer_updates"],
            env=environment, check=True, timeout=120,
        )
    finally:
        stop_process(daemon, label="corvid daemon")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--target", help="Cargo target used to build the executable")
    parser.add_argument("--release", action="store_true", help="Use release test binaries")
    parser.add_argument("--screenshot", type=Path)
    args = parser.parse_args()
    cargo_options = ["--target", args.target] if args.target else []
    if args.release:
        cargo_options.append("--release")
    result = subprocess.run(
        ["cargo", "test", "--locked", "--offline", *cargo_options,
         "-p", "corvid-desktop", "--bin", "corvid-desktop", "--no-run", "--message-format=json"],
        capture_output=True, text=True, check=True,
    )
    artifacts = [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
    test_binary, = [Path(item["executable"]) for item in artifacts
                    if item.get("reason") == "compiler-artifact" and item.get("executable")
                    and item.get("profile", {}).get("test")]
    with tempfile.TemporaryDirectory(prefix="cv-up-", dir=Path.home()) as temporary:
        verify(args, Path(temporary), test_binary)


if __name__ == "__main__":
    main()
