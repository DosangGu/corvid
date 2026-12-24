#!/usr/bin/env python3
"""Exercise Windows Setup install, upgrade, and removal in isolated paths."""
import argparse
from pathlib import Path
import subprocess
import sys
import time
import zipfile

ROOT = Path(__file__).resolve().parents[3]
for _path in (str(ROOT / "deploy"), str(ROOT / "tests/platform/common")):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from harness import fixture_directory, stop_process_tree
from native_package import build, unpack
from package import digest, write_json

PREVIOUS = "0.0.0-native-test"


def command(args, **kwargs):
    return subprocess.run(args, check=True, timeout=180, **kwargs)


def previous_archive(archive, fixture):
    payload = fixture / "previous"
    metadata = unpack(archive, payload)
    metadata["version"] = PREVIOUS
    write_json(payload / "package.json", metadata)
    sums = payload / "files.sha256"
    files = sorted(file for file in payload.rglob("*") if file.is_file() and file != sums)
    sums.write_text("".join(
        f"{digest(file)}  {file.relative_to(payload).as_posix()}\n" for file in files
    ), encoding="utf-8", newline="\n")
    files.append(sums)
    previous = fixture / f"corvid-desktop-{PREVIOUS}-{metadata['target']}.zip"
    with zipfile.ZipFile(previous, "w", compression=zipfile.ZIP_DEFLATED) as stream:
        for file in files:
            stream.write(file, file.relative_to(payload).as_posix())
    previous.with_name(previous.name + ".sha256").write_text(
        f"{digest(previous)}  {previous.name}\n", encoding="utf-8", newline="\n"
    )
    return previous


def check_payload(directory, owner):
    assert (directory / "native-package").read_text().strip() == owner
    for line in (directory / "files.sha256").read_text().splitlines():
        checksum, name = line.split("  ", 1)
        assert digest(directory / name) == checksum, name


def run_lifecycle(old_executable, new_executable, fixture, install_next):
    runtime = fixture / "run"
    state = fixture / "state"
    daemon = subprocess.Popen(
        [old_executable, "--runtime-dir", runtime, "daemon", "--state-dir", state],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        start = time.monotonic()
        while time.monotonic() - start < 10:
            probe = subprocess.run(
                [old_executable, "--runtime-dir", runtime, "control", "host"],
                capture_output=True, timeout=5,
            )
            if probe.returncode == 0:
                break
            assert daemon.poll() is None, "fixture daemon exited"
            time.sleep(0.1)
        else:
            raise AssertionError("fixture daemon did not start")
        sentinel = state / "native-install-sentinel"
        sentinel.write_text("retained\n", encoding="utf-8")
        install_next()
        after = command([new_executable, "--runtime-dir", runtime, "control", "host"],
                        capture_output=True)
        assert after.stdout == probe.stdout
        assert daemon.poll() is None
    finally:
        stop_process_tree(daemon, timeout=10)
    return sentinel


def windows(previous, current, fixture):
    import winreg

    key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F92E7F9-5DFB-41BF-8CCD-2B746106A7D9}_is1"
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key):
            raise ValueError("Use a clean Windows account for the native installer test")
    except FileNotFoundError:
        pass
    root = fixture / "Corvid Native Fixture"
    flags = ["/SP-", "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART",
             "/NOCLOSEAPPLICATIONS", "/NORESTARTAPPLICATIONS"]

    def install(setup):
        command([setup, *flags, "/NOICONS", f"/DIR={root}"])

    install(previous)
    try:
        old = root / "versions" / PREVIOUS
        check_payload(old, "windows-setup")
        assert (root / "current.txt").read_text().strip() == PREVIOUS
        executable = root / "bin/corvid.exe"

        def update():
            args = [current, *flags, f"/DIR={root}"]
            stale = subprocess.run([*args, "/CORVIDUPDATEFROM=0.0.0"], timeout=180)
            assert stale.returncode == 7, stale.returncode
            assert (root / "current.txt").read_text().strip() == PREVIOUS
            command([*args, f"/CORVIDUPDATEFROM={PREVIOUS}"])

        sentinel = run_lifecycle(old / "corvid.exe", executable, fixture, update)
        version = (root / "current.txt").read_text().strip()
        assert version != PREVIOUS
        check_payload(root / "versions" / version, "windows-setup")
        # The old foreground daemon owns its image until run_lifecycle closes it.
        deadline = time.monotonic() + 35
        while old.exists() and time.monotonic() < deadline:
            time.sleep(0.1)
        assert not old.exists(), "retirement worker did not collect the released package"
        result = command([executable, "--version"], capture_output=True)
        assert result.stdout.strip() == f"corvid {version}".encode()
    finally:
        command([root / "unins000.exe", "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
        # Inno's self-removal helper can outlive the process we waited for,
        # particularly under Windows ARM64 emulation. Do not race its EXE lock
        # when TemporaryDirectory removes this fixture.
        deadline = time.monotonic() + 30
        while (root / "unins000.exe").exists():
            if time.monotonic() >= deadline:
                raise AssertionError("Uninstaller did not finish removing itself")
            time.sleep(0.1)
    assert not (root / "current.txt").exists()
    assert sentinel.read_text() == "retained\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--iscc", type=Path)
    args = parser.parse_args()
    with fixture_directory(None, prefix="corvid-native-test-") as fixture:
        archive = previous_archive(args.archive, fixture)
        build(archive, fixture, args.iscc)
        previous, = fixture.glob("corvid-desktop-*-setup.exe")
        windows(previous, args.package.resolve(), fixture)
    print("PASS native install, upgrade with live daemon, and uninstall")
