#!/usr/bin/env python3
"""Validate, package, and publish independent first-party Corvid plugin releases."""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import shutil
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parent.parent
REPOSITORY = "DosangGu/corvid"
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*))?$"
)

REMOTE_TARGETS = (
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-apple-darwin",
)
LOCAL_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-apple-darwin",
)
WINDOWS_TARGETS = ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")

PLUGIN_CONFIGS = {
    "ai-agents": {
        "dir": "plugins/ai-agents",
        "crate": "corvid-ai-agents",
        "binary": "corvid-ai-agents",
        "targets": REMOTE_TARGETS,
        "recommended": True,
    },
    "agent-deck": {
        "dir": "plugins/agent-deck",
        "crate": "corvid-agent-deck-ui",
        "binary": "corvid-agent-deck",
        "targets": LOCAL_TARGETS,
        "recommended": True,
    },
    "code-guide": {
        "dir": "plugins/code-guide",
        "crate": "corvid-code-guide",
        "binary": "corvid-code-guide",
        "targets": REMOTE_TARGETS,
        "recommended": True,
    },
    "code-reader": {
        "dir": "plugins/code-reader",
        "crate": "corvid-code-reader",
        "binary": "corvid-code-reader",
        "targets": LOCAL_TARGETS,
        "recommended": True,
    },
}


def parse_semver(raw):
    match = SEMVER_RE.fullmatch(raw)
    if match is None:
        raise ValueError(f"Invalid SemVer version: {raw!r}")
    major, minor, patch, prerelease = match.groups()
    return (int(major), int(minor), int(patch), prerelease or "")


def semver_sort_key(raw):
    major, minor, patch, pre = parse_semver(raw)
    return (major, minor, patch, 1 if not pre else 0, pre)


def parse_plugin_tag(tag):
    match = re.fullmatch(r"plugin-([a-z0-9-]+)-v(.+)", tag)
    if match is None:
        raise ValueError(f"Invalid plugin release tag {tag!r}; expected plugin-<slug>-v<semver>")
    slug, version = match.groups()
    if slug not in PLUGIN_CONFIGS:
        raise ValueError(f"Unknown plugin slug {slug!r}")
    parse_semver(version)
    return slug, version


def digest_bytes(data):
    return hashlib.sha256(data).hexdigest()


def digest_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def validate_plugin(slug, tag=None):
    if slug not in PLUGIN_CONFIGS:
        raise ValueError(f"Unknown plugin slug: {slug}")
    cfg = PLUGIN_CONFIGS[slug]
    plugin_dir = ROOT / cfg["dir"]
    cargo = tomllib.loads((plugin_dir / "Cargo.toml").read_text(encoding="utf-8"))
    cargo_version = cargo["package"]["version"]
    parse_semver(cargo_version)
    manifest = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))
    manifest_version = manifest["version"]
    if cargo_version != manifest_version:
        raise ValueError(
            f"{slug}: Cargo.toml version ({cargo_version}) != plugin.json version ({manifest_version})"
        )
    if tag is not None:
        tag_slug, tag_version = parse_plugin_tag(tag)
        if tag_slug != slug or tag_version != cargo_version:
            raise ValueError(
                f"{slug}: tag {tag!r} does not match Cargo.toml/plugin.json version {cargo_version}"
            )
    return cargo_version, manifest


def write_deterministic_tar_gz(entries, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    with gzip.GzipFile(destination, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as archive:
            for arc_name, data, mode in sorted(entries, key=lambda item: item[0]):
                info = tarfile.TarInfo(name=arc_name)
                info.size = len(data)
                info.mode = mode
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                archive.addfile(info, io.BytesIO(data))


def write_deterministic_zip(entries, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(destination, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for arc_name, data, _mode in sorted(entries, key=lambda item: item[0]):
            info = zipfile.ZipInfo(arc_name, date_time=(1980, 1, 1, 0, 0, 0))
            archive.writestr(info, data)


def collect_dir_entries(root_dir, prefix):
    items = []
    for path in sorted(root_dir.rglob("*")):
        if path.is_file():
            rel = f"{prefix}/{path.relative_to(root_dir).as_posix()}"
            mode = 0o755 if path.stat().st_mode & 0o111 else 0o644
            items.append((rel, path.read_bytes(), mode))
    return items


def package_plugin(args):
    version, manifest = validate_plugin(args.plugin, args.tag)
    cfg = PLUGIN_CONFIGS[args.plugin]
    if args.target not in cfg["targets"]:
        raise ValueError(f"Target {args.target} is not configured for plugin {args.plugin}")
    plugin_dir = ROOT / cfg["dir"]
    windows = args.target in WINDOWS_TARGETS
    ext = "zip" if windows else "tar.gz"
    tag = args.tag or f"plugin-{args.plugin}-v{version}"
    asset_name = f"{cfg['binary']}-{version}-{args.target}.{ext}"
    archive_path = args.output / asset_name

    entries = [
        ("plugin.json", (plugin_dir / "plugin.json").read_bytes(), 0o644),
    ]
    license_path = plugin_dir / "LICENSE"
    if license_path.is_file():
        entries.append(("LICENSE", license_path.read_bytes(), 0o644))

    if args.macos_app is not None:
        if not args.macos_app.is_dir():
            raise ValueError(f"Missing macOS .app bundle directory: {args.macos_app}")
        entries.extend(collect_dir_entries(args.macos_app, args.macos_app.name))
    else:
        if not args.binary.is_file():
            raise ValueError(f"Missing plugin binary: {args.binary}")
        entrypoint = manifest["entrypoint"]
        bin_name = entrypoint["windows"] if windows else entrypoint["unix"]
        entries.append((bin_name, args.binary.read_bytes(), 0o755))

    if windows:
        write_deterministic_zip(entries, archive_path)
    else:
        write_deterministic_tar_gz(entries, archive_path)

    sha = digest_file(archive_path)
    size = archive_path.stat().st_size
    archive_path.with_name(asset_name + ".sha256").write_text(
        f"{sha}  {asset_name}\n", encoding="utf-8", newline="\n"
    )

    url = f"https://github.com/{REPOSITORY}/releases/download/{tag}/{asset_name}"
    meta = {
        "schema_version": 2,
        "slug": args.plugin,
        "id": manifest["id"],
        "name": manifest["name"],
        "description": manifest.get("contributions", {}).get("settings", {}).get("description")
        or f"Official Corvid plugin: {manifest['name']}",
        "publisher": manifest["publisher"],
        "repo": REPOSITORY,
        "homepage": f"https://github.com/{REPOSITORY}/tree/main/{cfg['dir']}",
        "scope": manifest.get("scope", []),
        "provides": manifest.get("provides", []),
        "requires": manifest.get("requires", []),
        "recommended": cfg["recommended"],
        "version": version,
        "tag": tag,
        "min_corvid_version": manifest["min_corvid_version"],
        "permissions": manifest.get("permissions", []),
        "target": args.target,
        "asset": {
            "name": asset_name,
            "url": url,
            "sha256": sha,
            "size": size,
        },
    }
    meta_path = args.output / f"{args.plugin}-{args.target}.meta.json"
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8", newline="\n")
    print(archive_path)


def update_registry(args):
    if args.registry is not None and args.registry.is_file():
        registry = json.loads(args.registry.read_text(encoding="utf-8"))
    else:
        registry = {"schema_version": 2, "plugins": []}
    registry["schema_version"] = 2
    by_id = {entry["id"]: entry for entry in registry.get("plugins", [])}

    for meta_path in args.release_meta:
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        plugin_id = meta["id"]
        entry = by_id.get(plugin_id)
        if entry is None:
            entry = {
                "id": plugin_id,
                "name": meta["name"],
                "description": meta["description"],
                "publisher": meta["publisher"],
                "repo": meta["repo"],
                "homepage": meta.get("homepage"),
                "scope": meta.get("scope", []),
                "provides": meta.get("provides", []),
                "requires": meta.get("requires", []),
                "recommended": meta.get("recommended", False),
                "releases": [],
            }
            by_id[plugin_id] = entry
        else:
            entry.update({
                "name": meta["name"],
                "description": meta["description"],
                "publisher": meta["publisher"],
                "repo": meta["repo"],
                "homepage": meta.get("homepage"),
                "scope": meta.get("scope", []),
                "provides": meta.get("provides", []),
                "requires": meta.get("requires", []),
                "recommended": meta.get("recommended", False),
            })

        releases = entry.setdefault("releases", [])
        rel = next((r for r in releases if r["version"] == meta["version"]), None)
        if rel is None:
            rel = {
                "version": meta["version"],
                "tag": meta["tag"],
                "min_corvid_version": meta["min_corvid_version"],
                "max_corvid_version": None,
                "permissions": meta.get("permissions", []),
                "assets": {},
            }
            releases.append(rel)
        else:
            rel["tag"] = meta["tag"]
            rel["min_corvid_version"] = meta["min_corvid_version"]
            rel["permissions"] = meta.get("permissions", [])
        rel.setdefault("assets", {})[meta["target"]] = {
            "url": meta["asset"]["url"],
            "sha256": meta["asset"]["sha256"],
            "size": meta["asset"]["size"],
        }
        releases.sort(key=lambda r: semver_sort_key(r["version"]), reverse=True)
        entry["latest_version"] = releases[0]["version"]

    registry["plugins"] = [by_id[k] for k in sorted(by_id)]
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(registry, indent=2) + "\n", encoding="utf-8", newline="\n")
    print(args.output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    cmd = sub.add_parser("validate")
    cmd.add_argument("--plugin", choices=sorted(PLUGIN_CONFIGS), required=True)
    cmd.add_argument("--tag")
    cmd.set_defaults(run=lambda a: print(f"Validated {a.plugin} {validate_plugin(a.plugin, a.tag)[0]}"))

    cmd = sub.add_parser("package")
    cmd.add_argument("--plugin", choices=sorted(PLUGIN_CONFIGS), required=True)
    cmd.add_argument("--target", required=True)
    cmd.add_argument("--tag")
    cmd.add_argument("--binary", type=Path)
    cmd.add_argument("--macos-app", type=Path)
    cmd.add_argument("--output", type=Path, required=True)
    cmd.set_defaults(run=package_plugin)

    cmd = sub.add_parser("update-registry")
    cmd.add_argument("--registry", type=Path)
    cmd.add_argument("--release-meta", type=Path, nargs="+", required=True)
    cmd.add_argument("--output", type=Path, required=True)
    cmd.set_defaults(run=update_registry)

    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
