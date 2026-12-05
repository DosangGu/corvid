#!/usr/bin/env python3
"""Prune workspace artifacts and dead build scratch files before caching Cargo."""

import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys


def path_size(path):
    if not path.exists():
        return 0
    if path.is_file() or path.is_symlink():
        try:
            return path.lstat().st_size
        except OSError:
            return 0
    total = 0
    for root, _, files in os.walk(path, followlinks=False):
        for name in files:
            try:
                total += (Path(root) / name).lstat().st_size
            except OSError:
                pass
    return total


def _handle_remove_readonly(func, path, _exc_info):
    try:
        os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
        func(path)
    except OSError:
        pass


def remove_entry(path):
    if not path.exists() and not path.is_symlink():
        return 0
    freed = path_size(path)
    try:
        if path.is_symlink() or path.is_file():
            try:
                os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
            except OSError:
                pass
            path.unlink(missing_ok=True)
        elif sys.version_info >= (3, 12):
            shutil.rmtree(path, onexc=_handle_remove_readonly)
        else:
            shutil.rmtree(path, onerror=_handle_remove_readonly)
    except OSError:
        return 0
    return freed


def load_external_metadata(manifest_dir):
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=manifest_dir,
        encoding="utf-8",
    )
    meta = json.loads(raw)
    workspace_ids = set(meta.get("workspace_members", []))
    external_pkgs = [p for p in meta.get("packages", []) if p["id"] not in workspace_ids]

    keep_build_names = set()
    keep_deps_names = set()
    for pkg in external_pkgs:
        names = [pkg["name"], pkg["name"].replace("-", "_")]
        for target in pkg.get("targets", []):
            tname = target["name"]
            names.extend([tname, tname.replace("-", "_")])
        for name in names:
            keep_build_names.add(name)
            keep_deps_names.add(name)
            keep_deps_names.add(f"lib{name}")

    keep_crates = {f"{p['name']}-{p['version']}.crate" for p in external_pkgs}
    keep_sys_srcs = {
        f"{p['name']}-{p['version']}" for p in external_pkgs if p["name"].endswith("-sys")
    }
    return keep_build_names, keep_deps_names, keep_crates, keep_sys_srcs


def matches_prefix(entry_name, keep_set):
    if entry_name in keep_set:
        return True
    stem = entry_name.split(".", 1)[0]
    if stem in keep_set:
        return True
    if "-" in stem:
        prefix = stem.rsplit("-", 1)[0]
        if prefix in keep_set:
            return True
    if "-" in entry_name:
        prefix = entry_name.rsplit("-", 1)[0]
        if prefix in keep_set:
            return True
    return False


def prune_ghostty_vt_sys_out(build_dir):
    freed = 0
    dead_subdirs = ("zig-cache", "zig-global", "src", "deps")

    def clean_hash_dir(hash_dir):
        nonlocal freed
        out_dir = hash_dir / "out"
        if not out_dir.is_dir():
            return
        for subdir in dead_subdirs:
            candidate = out_dir / subdir
            if candidate.exists():
                freed += remove_entry(candidate)

    v2_dir = build_dir / "ghostty-vt-sys"
    if v2_dir.is_dir():
        for hash_dir in v2_dir.iterdir():
            if hash_dir.is_dir():
                clean_hash_dir(hash_dir)

    for entry in build_dir.iterdir():
        if entry.is_dir() and entry.name.startswith("ghostty-vt-sys-"):
            clean_hash_dir(entry)

    return freed


def prune_profile_dir(profile_dir, keep_build_names, keep_deps_names):
    if not profile_dir.is_dir():
        return 0
    freed = 0

    for entry in list(profile_dir.iterdir()):
        if entry.is_dir() and entry.name in ("build", "deps", ".fingerprint"):
            continue
        freed += remove_entry(entry)

    build_dir = profile_dir / "build"
    if build_dir.is_dir():
        for entry in list(build_dir.iterdir()):
            if not matches_prefix(entry.name, keep_build_names):
                freed += remove_entry(entry)
        freed += prune_ghostty_vt_sys_out(build_dir)

    fp_dir = profile_dir / ".fingerprint"
    if fp_dir.is_dir():
        for entry in list(fp_dir.iterdir()):
            if not matches_prefix(entry.name, keep_build_names):
                freed += remove_entry(entry)

    deps_dir = profile_dir / "deps"
    if deps_dir.is_dir():
        for entry in list(deps_dir.iterdir()):
            if not matches_prefix(entry.name, keep_deps_names):
                freed += remove_entry(entry)

    return freed


def prune_cargo_home(cargo_home, keep_crates, keep_sys_srcs):
    if not cargo_home.is_dir():
        return 0
    freed = 0

    creds = cargo_home / "credentials.toml"
    if creds.exists():
        freed += remove_entry(creds)

    src_root = cargo_home / "registry" / "src"
    if src_root.is_dir():
        for reg_dir in src_root.iterdir():
            if not reg_dir.is_dir():
                continue
            for crate_dir in list(reg_dir.iterdir()):
                if crate_dir.name not in keep_sys_srcs:
                    freed += remove_entry(crate_dir)

    cache_root = cargo_home / "registry" / "cache"
    if cache_root.is_dir():
        for reg_dir in cache_root.iterdir():
            if not reg_dir.is_dir():
                continue
            for crate_file in list(reg_dir.iterdir()):
                if crate_file.name not in keep_crates:
                    freed += remove_entry(crate_file)

    return freed


def format_mb(num_bytes):
    return f"{num_bytes / (1024 * 1024):.1f} MB"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile_dirs", nargs="+", help="Cargo profile directories to prune")
    parser.add_argument(
        "--cargo-home",
        default=os.environ.get("CARGO_HOME") or str(Path.home() / ".cargo"),
        help="Path to CARGO_HOME",
    )
    parser.add_argument(
        "--manifest-dir",
        default=".",
        help="Directory containing Cargo.toml for cargo metadata",
    )
    args = parser.parse_args()

    keep_build_names, keep_deps_names, keep_crates, keep_sys_srcs = load_external_metadata(
        Path(args.manifest_dir)
    )

    freed = 0
    remaining = 0
    for raw_dir in args.profile_dirs:
        pdir = Path(raw_dir)
        freed += prune_profile_dir(pdir, keep_build_names, keep_deps_names)
        remaining += path_size(pdir)

    cargo_home = Path(args.cargo_home)
    freed += prune_cargo_home(cargo_home, keep_crates, keep_sys_srcs)
    remaining += path_size(cargo_home / "registry") + path_size(cargo_home / "git")

    print(
        f"Pruned Cargo cache: freed {format_mb(freed)}, remaining {format_mb(remaining)}"
    )


if __name__ == "__main__":
    main()
