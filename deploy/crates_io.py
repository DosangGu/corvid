#!/usr/bin/env python3
"""Verify or publish the Corvid TUI source packages."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from urllib.error import HTTPError
from urllib.request import urlopen

from release import ROOT, validate

ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
PACKAGE_WARNING_SUMMARY_RE = re.compile(
    r"^warning: `([^`]+)` \(([^)]+)\) generated (\d+) warnings?(?:\s|$)"
)


def find_package_warnings(output, names):
    """Return Cargo warning summary lines targeting any crate in `names`."""
    target_names = set(names)
    matches = []
    for raw_line in output.splitlines():
        line = ANSI_ESCAPE_RE.sub("", raw_line).strip()
        match = PACKAGE_WARNING_SUMMARY_RE.match(line)
        if match and match.group(1) in target_names and int(match.group(3)) > 0:
            matches.append(line)
    return matches


def package_arguments(names):
    return [argument for name in names for argument in ("-p", name)]


def cargo_home():
    configured = os.environ.get("CARGO_HOME")
    return Path(configured) if configured else Path.home() / ".cargo"


def clear_packaged_crate_cache(names, version):
    """Drop stale unpacked/cached local-overlay crates for the same version.

    Cargo unpacks `cargo package` / `cargo publish` workspace crates under
    synthetic empty-host registry directories (`registry/{src,cache}/-*`) keyed
    only by `(name, version)`. Persistent runners can therefore reuse an older
    commit's unpacked sources across runs at the same version. Leave remote
    registries such as `index.crates.io-*` untouched.
    """
    registry = cargo_home() / "registry"
    for subdir in ("src", "cache"):
        root = registry / subdir
        if not root.is_dir():
            continue
        for overlay in root.glob("-*"):
            if not overlay.is_dir():
                continue
            for name in names:
                if subdir == "src":
                    target = overlay / f"{name}-{version}"
                    if target.exists():
                        shutil.rmtree(target)
                else:
                    archive = overlay / f"{name}-{version}.crate"
                    if archive.exists():
                        archive.unlink()


def verify(names, version, target):
    clear_packaged_crate_cache(names, version)
    process = subprocess.Popen(
        ["cargo", "package", "--locked", "--registry", "crates-io",
         "--no-default-features", *package_arguments(names)],
        cwd=ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    output_lines = []
    assert process.stdout is not None
    for line in process.stdout:
        sys.stdout.write(line)
        output_lines.append(line)
    if process.wait() != 0:
        raise subprocess.CalledProcessError(process.returncode, process.args)
    warnings = find_package_warnings("".join(output_lines), names)
    if warnings:
        joined = "\n".join(warnings)
        raise ValueError(f"Packaged workspace crates emitted warnings:\n{joined}")
    binary = target / "debug" / ("corvid.exe" if os.name == "nt" else "corvid")
    actual = subprocess.check_output([binary, "--version"], text=True, cwd=target).strip()
    if actual != f"corvid {version}":
        raise ValueError(f"Unexpected packaged binary version: {actual!r}")
    print(actual)


def is_published(name, version):
    url = f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}"
    try:
        with urlopen(url, timeout=30) as response:
            for line in response:
                entry = json.loads(line)
                if entry["vers"] == version:
                    if entry["yanked"]:
                        raise ValueError(f"{name} {version} is yanked on crates.io")
                    return True
    except HTTPError as error:
        if error.code != 404:
            raise
    return False


def publish(names, version):
    subprocess.run(
        ["git", "describe", "--exact-match", "--tags", "--match", f"v{version}", "HEAD"],
        cwd=ROOT, check=True,
    )
    # Cargo rejects an entire invocation if any selected version already exists.
    # On retry it can resolve the published dependencies from the registry.
    remaining = [name for name in names if not is_published(name, version)]
    if remaining:
        clear_packaged_crate_cache(remaining, version)
        subprocess.run(
            ["cargo", "publish", "--locked", "--registry", "crates-io",
             "--no-default-features", *package_arguments(remaining)],
            cwd=ROOT, check=True,
        )
    else:
        print(f"All Corvid {version} crates are already published")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["verify", "publish"])
    args = parser.parse_args()

    version = validate()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--locked", "--format-version", "1"],
        cwd=ROOT,
    ))
    names = sorted(package["name"] for package in metadata["packages"]
                   if package["publish"] == ["crates-io"])
    if "corvid-tui" not in names:
        raise ValueError("corvid-tui must be enabled for crates.io publication")
    if args.command == "verify":
        verify(names, version, Path(metadata["target_directory"]))
    else:
        publish(names, version)
