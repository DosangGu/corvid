#!/usr/bin/env python3
"""Build an Apple Silicon app and drag-to-install DMG with optional Developer ID signing and notarization."""
import argparse
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path, PurePosixPath

from package import MACOS, ROOT, copy, digest, write_json

BUNDLE_IDENTIFIER = "app.corvid.desktop"
DEVELOPER_ID_PREFIX = "Authority=Developer ID Application:"
RUNTIME_FLAG_RE = re.compile(r"flags=0x[0-9a-fA-F]+\([^)]*\bruntime\b")


def run(*args):
    subprocess.run([str(arg) for arg in args], check=True)


def signing_identity():
    return os.environ.get("CORVID_MACOS_SIGN_IDENTITY", "").strip() or None


def signing_keychain():
    return os.environ.get("CORVID_MACOS_KEYCHAIN", "").strip() or None


def notarize_enabled():
    enabled = os.environ.get("CORVID_MACOS_NOTARIZE") == "1"
    if enabled and signing_identity() is None:
        raise ValueError("CORVID_MACOS_NOTARIZE=1 requires CORVID_MACOS_SIGN_IDENTITY")
    return enabled


def notary_credentials():
    key_path = os.environ.get("CORVID_APPLE_API_KEY_PATH", "").strip()
    key_id = os.environ.get("CORVID_APPLE_API_KEY_ID", "").strip()
    issuer_id = os.environ.get("CORVID_APPLE_API_ISSUER_ID", "").strip()
    if not key_path or not key_id or not issuer_id:
        raise ValueError(
            "CORVID_MACOS_NOTARIZE=1 requires CORVID_APPLE_API_KEY_PATH, "
            "CORVID_APPLE_API_KEY_ID, and CORVID_APPLE_API_ISSUER_ID"
        )
    if not Path(key_path).is_file():
        raise ValueError(f"App Store Connect API key file does not exist: {key_path}")
    return key_path, key_id, issuer_id


def plist(app, name, executable, identifier, version, background=False):
    resources = app / "Contents/Resources"
    resources.mkdir(parents=True)
    with (app / "Contents/Info.plist").open("wb") as output:
        plistlib.dump({
            "CFBundleName": name, "CFBundleDisplayName": name,
            "CFBundleIdentifier": identifier, "CFBundleExecutable": executable,
            "CFBundlePackageType": "APPL", "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleShortVersionString": version.split("-")[0],
            "CFBundleVersion": version.split("-")[0], "CFBundleIconFile": "corvid.icns",
            "LSMinimumSystemVersion": "15.0", "LSUIElement": background,
            "NSHighResolutionCapable": True,
        }, output)


def icon(destination):
    with tempfile.TemporaryDirectory() as temporary:
        iconset = Path(temporary) / "corvid.iconset"
        iconset.mkdir()
        for size in [16, 32, 128, 256, 512]:
            for scale in [1, 2]:
                name = f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png"
                run("sips", "-z", size * scale, size * scale, ROOT / "assets/icons/corvid.png",
                    "--out", iconset / name)
        run("iconutil", "-c", "icns", "-o", destination, iconset)


def sign(path, *, runtime=True, entitlements=None):
    identity = signing_identity()
    if identity is None:
        run("codesign", "--force", "--sign", "-", "--timestamp=none", path)
        return
    command = ["codesign", "--force", "--sign", identity, "--timestamp"]
    if runtime:
        command.extend(["--options", "runtime"])
    keychain = signing_keychain()
    if keychain is not None:
        command.extend(["--keychain", keychain])
    if entitlements is not None:
        command.extend(["--entitlements", str(entitlements)])
    command.append(path)
    run(*command)


def verify_developer_id(path, *, require_runtime=True):
    result = subprocess.run(
        ["codesign", "--display", "--verbose=4", str(path)],
        capture_output=True, text=True, check=True,
    )
    details = result.stderr
    if DEVELOPER_ID_PREFIX not in details:
        raise ValueError(f"Expected Developer ID Application signature on {path}:\n{details}")
    if require_runtime and RUNTIME_FLAG_RE.search(details) is None:
        raise ValueError(f"Expected Hardened Runtime flag on {path}:\n{details}")


def staple(path):
    for attempt in range(3):
        result = subprocess.run(
            ["xcrun", "stapler", "staple", str(path)],
            capture_output=True, text=True,
        )
        print(result.stdout, end="", flush=True)
        print(result.stderr, end="", file=sys.stderr, flush=True)
        if result.returncode == 0:
            run("xcrun", "stapler", "validate", path)
            return
        if attempt == 2:
            result.check_returncode()
        delay = 10 * (attempt + 1)
        print(f"Retrying stapler staple for {path} in {delay}s (attempt {attempt + 2}/3)",
              file=sys.stderr, flush=True)
        time.sleep(delay)


def notarize_archive(archive_path):
    key_path, key_id, issuer_id = notary_credentials()
    result = subprocess.run(
        [
            "xcrun", "notarytool", "submit", str(archive_path),
            "--key", key_path, "--key-id", key_id, "--issuer", issuer_id,
            "--wait", "--output-format", "json",
        ],
        capture_output=True, text=True,
    )
    submission_id = None
    status = None
    try:
        payload = json.loads(result.stdout) if result.stdout.strip() else {}
    except json.JSONDecodeError:
        payload = {}
    if isinstance(payload, dict):
        submission_id = payload.get("id")
        status = payload.get("status")
    print(f"Notarization submission id={submission_id or 'unknown'} status={status or 'unknown'}", flush=True)
    if result.returncode != 0 or status != "Accepted":
        if result.stdout.strip():
            print(result.stdout, file=sys.stderr, flush=True)
        if result.stderr.strip():
            print(result.stderr, file=sys.stderr, flush=True)
        if submission_id:
            log = subprocess.run(
                [
                    "xcrun", "notarytool", "log", str(submission_id),
                    "--key", key_path, "--key-id", key_id, "--issuer", issuer_id,
                ],
                capture_output=True, text=True,
            )
            if log.stdout.strip():
                print(f"Notarization log ({submission_id}):\n{log.stdout}", file=sys.stderr, flush=True)
            if log.stderr.strip():
                print(log.stderr, file=sys.stderr, flush=True)
        raise RuntimeError(
            f"Apple notarization failed for {archive_path.name} "
            f"(id={submission_id or 'unknown'}, status={status or 'unknown'}, exit={result.returncode})"
        )


def notarize(path, *, staple_ticket=False):
    path = Path(path)
    if path.suffix == ".dmg":
        notarize_archive(path)
    else:
        with tempfile.TemporaryDirectory(prefix="corvid-notarize-") as temporary:
            archive = Path(temporary) / f"{path.name}.zip"
            run("/usr/bin/ditto", "-c", "-k", "--keepParent", path, archive)
            notarize_archive(archive)
    if staple_ticket:
        staple(path)


def sign_binaries(paths):
    if sys.platform != "darwin":
        raise ValueError("Sign macOS binaries on macOS")
    resolved = [Path(path).resolve() for path in paths]
    if not resolved:
        raise ValueError("Specify at least one binary to sign")
    for path in resolved:
        if not path.is_file():
            raise ValueError(f"Binary to sign does not exist: {path}")
    identity = signing_identity()
    should_notarize = notarize_enabled()
    for path in resolved:
        # GitHub artifact downloads strip Unix mode bits; restore +x before signing and validation.
        path.chmod(0o755)
        sign(path, runtime=True)
        run("codesign", "--verify", "--strict", path)
        if identity is not None:
            verify_developer_id(path, require_runtime=True)
    if should_notarize:
        with tempfile.TemporaryDirectory(prefix="corvid-notarize-bins-") as temporary:
            stage = Path(temporary) / "binaries"
            stage.mkdir()
            for path in resolved:
                copy(path, stage / path.name, executable=True)
            archive = Path(temporary) / "binaries.zip"
            run("/usr/bin/ditto", "-c", "-k", stage, archive)
            notarize_archive(archive)


def build_relaunch_helper(app):
    relaunch = app / "Contents/Helpers/corvid-relaunch"
    relaunch.parent.mkdir(parents=True, exist_ok=True)
    run("xcrun", "swiftc", "-O", "-parse-as-library", "-target", "arm64-apple-macosx15.0",
        ROOT / "deploy/macos/relaunch.swift", "-o", relaunch)
    sign(relaunch)


def app_bundle(stage, version):
    if sys.platform != "darwin":
        raise ValueError("Build the macOS app on macOS")
    identity = signing_identity()
    should_notarize = notarize_enabled()
    app = stage / "Corvid.app"
    binaries = app / "Contents/MacOS"
    binaries.mkdir(parents=True)
    for name in ["corvid", "corvidd", "corvid-desktop"]:
        shutil.move(stage / name, binaries / name)
    plist(app, "Corvid", "corvid-desktop", BUNDLE_IDENTIFIER, version)
    copy(stage / "package.json", app / "Contents/Resources/package.json")
    shutil.move(stage / "daemon", app / "Contents/Resources/daemon")
    icon(app / "Contents/Resources/corvid.icns")
    copy(stage / "LICENSE", app / "Contents/Resources/LICENSE")
    copy(stage / "STIX-OFL.txt", app / "Contents/Resources/STIX-OFL.txt")
    sign(binaries / "corvid")
    sign(binaries / "corvidd")
    build_relaunch_helper(app)
    # Remote runtime manifests describe the exact transferred bytes. Do not re-sign them.
    if identity is not None:
        embedded_daemon = app / "Contents/Resources/daemon" / MACOS / "corvid"
        run("codesign", "--verify", "--strict", embedded_daemon)
        verify_developer_id(embedded_daemon, require_runtime=True)
    shutil.rmtree(stage / "icons")
    sign(app)
    run("codesign", "--verify", "--deep", "--strict", app)
    if identity is not None:
        verify_developer_id(app, require_runtime=True)
    if should_notarize:
        # Notarize and staple before package.py computes files.sha256 so tar.gz installs carry CodeTicket.
        notarize(app, staple_ticket=True)


def asset_name(version):
    return f"corvid-desktop-{version}-{MACOS}.dmg"


def create_dmg(volume, artifact):
    command = [
        "hdiutil", "create", "-ov", "-volname", "Corvid", "-srcfolder", str(volume),
        "-format", "UDZO", str(artifact),
    ]
    # DiskImages can briefly fail to obtain exclusive access on hosted macOS runners.
    for attempt in range(3):
        result = subprocess.run(
            command, stderr=subprocess.PIPE, text=True, env=dict(os.environ, LC_ALL="C"),
        )
        print(result.stderr, end="", file=sys.stderr, flush=True)
        if result.returncode == 0:
            return
        if "hdiutil: create failed - Resource busy" not in result.stderr or attempt == 2:
            result.check_returncode()
        artifact.unlink(missing_ok=True)
        delay = 5 * (attempt + 1)
        print(f"Retrying DMG creation in {delay}s (attempt {attempt + 2}/3)",
              file=sys.stderr, flush=True)
        time.sleep(delay)


def build(archive, output):
    if sys.platform != "darwin":
        raise ValueError("Build DMGs on macOS")
    identity = signing_identity()
    should_notarize = notarize_enabled()
    if archive.with_name(archive.name + ".sha256").read_text().split() != [digest(archive), archive.name]:
        raise ValueError("Desktop archive checksum mismatch")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="corvid-dmg-") as temporary:
        stage = Path(temporary)
        with tarfile.open(archive) as stream:
            seen = set()
            total = 0
            for member in stream.getmembers():
                path = PurePosixPath(member.name)
                if (not member.isfile() or path.is_absolute() or ".." in path.parts
                        or member.name != path.as_posix() or member.name in seen
                        or any(not re.fullmatch(r"[a-zA-Z0-9_. -]+", part) for part in path.parts)):
                    raise ValueError("Invalid macOS archive member")
                seen.add(member.name)
                total += member.size
                if len(seen) > 1024 or total > 1024 * 1024 * 1024:
                    raise ValueError("macOS archive exceeds payload limits")
            stream.extractall(stage, filter="data")
        metadata = json.loads((stage / "package.json").read_text())
        version, revision = metadata["version"], metadata["source_revision"]
        if (metadata.get("schema_version") != 1 or metadata["product"] != "desktop"
                or metadata["target"] != MACOS or not re.fullmatch(r"[a-f0-9]{40}", revision)
                or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?", version)
                or archive.name != f"corvid-desktop-{version}-{MACOS}.tar.gz"):
            raise ValueError("Expected an identified Apple Silicon Desktop archive")
        checksums = {}
        for line in (stage / "files.sha256").read_text().splitlines():
            checksum, name = line.split("  ", 1)
            if name in checksums:
                raise ValueError("Duplicate macOS payload checksum")
            checksums[name] = checksum
        actual = {path.relative_to(stage).as_posix(): digest(path)
                  for path in stage.rglob("*") if path.is_file() and path != stage / "files.sha256"}
        if checksums != actual:
            raise ValueError("Desktop payload checksum mismatch")
        app = stage / "Corvid.app"
        run("codesign", "--verify", "--deep", "--strict", app)
        if identity is not None:
            verify_developer_id(app, require_runtime=True)
        volume = stage / "volume"
        volume.mkdir()
        shutil.move(app, volume / app.name)
        (volume / "Applications").symlink_to("/Applications")
        artifact = output / asset_name(version)
        create_dmg(volume, artifact)
        if identity is not None:
            sign(artifact, runtime=False)
            run("codesign", "--verify", "--verbose", artifact)
            verify_developer_id(artifact, require_runtime=False)
        if should_notarize:
            notarize(artifact, staple_ticket=True)
    checksum = digest(artifact)
    artifact.with_name(artifact.name + ".sha256").write_text(f"{checksum}  {artifact.name}\n")
    write_json(artifact.with_name(artifact.name + ".provenance.json"), {
        "schema_version": 1, "source_revision": revision, "version": version,
        "target": MACOS, "archive": archive.name, "archive_sha256": digest(archive),
        "sha256": checksum, "size": artifact.stat().st_size,
    })


def verify(directory, version, revision):
    name = asset_name(version)
    artifact = directory / name
    archive = f"corvid-desktop-{version}-{MACOS}.tar.gz"
    checksum = digest(artifact)
    expected = {
        "schema_version": 1, "source_revision": revision, "version": version,
        "target": MACOS, "archive": archive, "archive_sha256": digest(directory / archive),
        "sha256": checksum, "size": artifact.stat().st_size,
    }
    if (json.loads(artifact.with_name(name + ".provenance.json").read_text()) != expected
            or artifact.with_name(name + ".sha256").read_text().split() != [checksum, name]):
        raise ValueError("DMG provenance mismatch")
    return name


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--archive", type=Path)
    mode.add_argument("--sign-binaries", type=Path, nargs="+")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.sign_binaries is not None:
        if args.output is not None:
            parser.error("--output cannot be combined with --sign-binaries")
        sign_binaries(args.sign_binaries)
    else:
        if args.output is None:
            parser.error("--archive requires --output")
        build(args.archive.resolve(), args.output.resolve())
