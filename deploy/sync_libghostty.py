#!/usr/bin/env python3
"""Refresh crates/corvid-ghostty-vt-sys/GHOSTTY.lock from an official libghostty-vt release."""

import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parent.parent
LOCK_PATH = ROOT / "crates" / "corvid-ghostty-vt-sys" / "GHOSTTY.lock"
MINISIGN_KEY = "RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV"
TAG_RE = re.compile(r"^vt-([0-9]+\.[0-9]+\.[0-9]+)$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


def fetch_bytes(url):
    with urlopen(url, timeout=30) as response:
        return response.read()


def resolve_commit(tag):
    api_url = f"https://api.github.com/repos/ghostty-org/ghostty/commits/{tag}"
    payload = json.loads(fetch_bytes(api_url))
    commit = payload.get("sha", "")
    if not COMMIT_RE.fullmatch(commit):
        raise ValueError(f"Unexpected commit SHA for {tag}: {commit!r}")
    return commit


def parse_sha256sums(text):
    sums = {}
    for line in text.splitlines():
        parts = line.strip().split()
        if len(parts) != 2:
            continue
        digest, name = parts
        if not SHA256_RE.fullmatch(digest):
            raise ValueError(f"Invalid sha256 digest in SHA256SUMS: {digest!r}")
        sums[name] = digest
    return sums


def verify_minisig(sums_bytes, sig_bytes):
    if shutil.which("minisign") is None:
        raise RuntimeError(
            "minisign is not installed; install minisign or pass --skip-minisig"
        )
    with tempfile.TemporaryDirectory() as tmp:
        sums_path = Path(tmp) / "SHA256SUMS"
        sig_path = Path(tmp) / "SHA256SUMS.minisig"
        sums_path.write_bytes(sums_bytes)
        sig_path.write_bytes(sig_bytes)
        subprocess.run(
            ["minisign", "-Vq", "-P", MINISIGN_KEY, "-m", str(sums_path)],
            check=True,
        )


def build_lock(tag, version, commit, sums):
    release = f"https://release.files.ghostty.org/libghostty-vt/{version}"
    source_file = f"libghostty-vt-{version}.tar.gz"
    deps_file = f"libghostty-vt-{version}-deps.tar.gz"
    xcframework_file = f"ghostty-vt-{version}.xcframework.zip"
    windows_x86_64_file = f"ghostty-vt-{version}-x86_64-windows-gnu.zip"
    windows_aarch64_file = f"ghostty-vt-{version}-aarch64-windows-gnu.zip"
    required = [
        source_file,
        deps_file,
        xcframework_file,
        windows_x86_64_file,
        windows_aarch64_file,
    ]
    missing = [name for name in required if name not in sums]
    if missing:
        raise ValueError(f"Missing required files in SHA256SUMS: {', '.join(missing)}")
    return "\n".join(
        [
            "# Pinned libghostty-vt release. Written by deploy/sync_libghostty.py.",
            f"commit = {commit}",
            f"tag = {tag}",
            f"version = {version}",
            f"url = {release}/{source_file}",
            f"sha256 = {sums[source_file]}",
            f"root = libghostty-vt-{version}",
            f"release = {release}",
            f"deps = {deps_file}",
            f"deps_sha256 = {sums[deps_file]}",
            f"deps_root = libghostty-vt-{version}-deps",
            f"xcframework = {xcframework_file}",
            f"xcframework_sha256 = {sums[xcframework_file]}",
            f"windows_x86_64 = {windows_x86_64_file}",
            f"windows_x86_64_sha256 = {sums[windows_x86_64_file]}",
            f"windows_aarch64 = {windows_aarch64_file}",
            f"windows_aarch64_sha256 = {sums[windows_aarch64_file]}",
            "",
        ]
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="Official libghostty-vt tag (for example vt-1.1.0)")
    parser.add_argument(
        "--commit",
        help="Explicit 40-character commit SHA for the tag (skips GitHub API lookup)",
    )
    parser.add_argument(
        "--skip-minisig",
        action="store_true",
        help="Skip minisign signature verification when minisign is unavailable",
    )
    args = parser.parse_args()

    match = TAG_RE.fullmatch(args.tag)
    if match is None:
        raise ValueError(f"Expected tag matching vt-X.Y.Z, got {args.tag!r}")
    version = match.group(1)

    if args.commit is not None:
        if not COMMIT_RE.fullmatch(args.commit):
            raise ValueError(f"Expected 40-character hex commit, got {args.commit!r}")
        commit = args.commit
    else:
        commit = resolve_commit(args.tag)

    release = f"https://release.files.ghostty.org/libghostty-vt/{version}"
    sums_bytes = fetch_bytes(f"{release}/SHA256SUMS")
    if not args.skip_minisig:
        sig_bytes = fetch_bytes(f"{release}/SHA256SUMS.minisig")
        verify_minisig(sums_bytes, sig_bytes)

    sums = parse_sha256sums(sums_bytes.decode("utf-8"))
    LOCK_PATH.write_text(build_lock(args.tag, version, commit, sums), encoding="utf-8")
    print(f"Updated {LOCK_PATH.relative_to(ROOT)} to {args.tag} ({commit})")


if __name__ == "__main__":
    main()
