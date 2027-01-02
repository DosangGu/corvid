#!/usr/bin/env python3
"""Validate and package the cross-platform Corvid Stream Deck (.streamDeckPlugin) bundle."""
import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parent.parent
BUNDLE_UUID = "app.corvid.streamdeck"
PLUGIN_DIR = ROOT / "plugins/stream-deck"
BUNDLE_DIR = PLUGIN_DIR / "bundle"
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*))?$"
)
ELGATO_VERSION_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$"
)


def parse_semver(raw):
    match = SEMVER_RE.fullmatch(raw)
    if match is None:
        raise ValueError(f"Invalid SemVer version: {raw!r}")
    major, minor, patch, prerelease = match.groups()
    return (int(major), int(minor), int(patch), prerelease or "")


def parse_tag(tag):
    prefix = "stream-deck-v"
    if not tag.startswith(prefix):
        raise ValueError(f"Invalid Stream Deck release tag {tag!r}; expected stream-deck-v<semver>")
    version = tag[len(prefix):]
    parse_semver(version)
    return version


def digest_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _validate_relative_code_path(label, raw):
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError(f"manifest.json missing non-empty {label}")
    rel = PurePosixPath(raw)
    if rel.is_absolute() or ".." in rel.parts or raw != rel.as_posix():
        raise ValueError(f"Invalid relative path for {label}: {raw!r}")
    return rel.as_posix()


def _validate_asset_exists(bundle_dir, label, raw_path, *, allow_icon_ext=False):
    if not isinstance(raw_path, str) or not raw_path.strip():
        raise ValueError(f"manifest.json missing non-empty {label}")
    rel = PurePosixPath(raw_path)
    if rel.is_absolute() or ".." in rel.parts:
        raise ValueError(f"Invalid relative path for {label}: {raw_path!r}")
    target = bundle_dir.joinpath(*rel.parts)
    if allow_icon_ext:
        candidates = (
            [target]
            if target.suffix
            else [target.with_suffix(".svg"), target.with_suffix(".png")]
        )
        if not any(candidate.is_file() for candidate in candidates):
            raise ValueError(f"Missing icon asset for {label}: {raw_path}")
        return
    if not target.is_file():
        raise ValueError(f"Missing bundle asset for {label}: {raw_path}")


def validate(tag=None, *, plugin_dir=PLUGIN_DIR):
    bundle_dir = plugin_dir / "bundle"
    cargo = tomllib.loads((plugin_dir / "Cargo.toml").read_text(encoding="utf-8"))
    cargo_version = cargo["package"]["version"]
    major, minor, patch, _pre = parse_semver(cargo_version)

    manifest = json.loads((bundle_dir / "manifest.json").read_text(encoding="utf-8"))
    if manifest.get("UUID") != BUNDLE_UUID:
        raise ValueError(f"manifest.json UUID must be {BUNDLE_UUID!r}, got {manifest.get('UUID')!r}")

    manifest_version = manifest.get("Version", "")
    version_match = ELGATO_VERSION_RE.fullmatch(manifest_version)
    if version_match is None:
        raise ValueError(
            f"manifest.json Version must be 4-part numeric (x.y.z.w), got {manifest_version!r}"
        )
    m_major, m_minor, m_patch = (int(version_match.group(i)) for i in (1, 2, 3))
    if (m_major, m_minor, m_patch) != (major, minor, patch):
        raise ValueError(
            f"manifest.json Version ({manifest_version}) does not match Cargo.toml version ({cargo_version})"
        )

    if not (plugin_dir / "LICENSE").is_file():
        raise ValueError(f"Missing LICENSE file in {plugin_dir}")

    for field in ("CodePathWin", "CodePathMac", "CodePathLin"):
        _validate_relative_code_path(field, manifest.get(field))

    _validate_asset_exists(bundle_dir, "Icon", manifest.get("Icon"), allow_icon_ext=True)
    _validate_asset_exists(
        bundle_dir, "CategoryIcon", manifest.get("CategoryIcon"), allow_icon_ext=True
    )

    actions = manifest.get("Actions")
    if not isinstance(actions, list) or not actions:
        raise ValueError("manifest.json must declare at least one action")
    for idx, action in enumerate(actions):
        _validate_asset_exists(
            bundle_dir, f"Actions[{idx}].Icon", action.get("Icon"), allow_icon_ext=True
        )
        pi_path = action.get("PropertyInspectorPath")
        if pi_path is not None:
            _validate_asset_exists(bundle_dir, f"Actions[{idx}].PropertyInspectorPath", pi_path)
        for s_idx, state in enumerate(action.get("States", [])):
            image = state.get("Image")
            if image is not None:
                _validate_asset_exists(
                    bundle_dir,
                    f"Actions[{idx}].States[{s_idx}].Image",
                    image,
                    allow_icon_ext=True,
                )

    if tag is not None:
        tag_version = parse_tag(tag)
        if tag_version != cargo_version:
            raise ValueError(
                f"Tag {tag!r} version ({tag_version}) does not match Cargo.toml version ({cargo_version})"
            )

    return cargo_version, manifest


def write_deterministic_sd_zip(entries, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(destination, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for arc_name, data, mode in sorted(entries, key=lambda item: item[0]):
            info = zipfile.ZipInfo(arc_name, date_time=(1980, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            # Mark entries as Unix so macOS/Linux extractors preserve executable bits.
            info.create_system = 3
            info.external_attr = (0o100000 | mode) << 16
            archive.writestr(info, data)


def package(args):
    version, manifest = validate(args.tag)
    binaries = [
        ("CodePathWin", args.windows_binary),
        ("CodePathMac", args.macos_binary),
        ("CodePathLin", args.linux_binary),
    ]
    supplied = [(field, path) for field, path in binaries if path is not None]
    if not supplied:
        raise ValueError("Specify at least one of --windows-binary, --macos-binary, or --linux-binary")

    root_prefix = f"{BUNDLE_UUID}.sdPlugin"
    entries = []
    for path in sorted(BUNDLE_DIR.rglob("*")):
        if path.is_file():
            rel = path.relative_to(BUNDLE_DIR).as_posix()
            entries.append((f"{root_prefix}/{rel}", path.read_bytes(), 0o644))
    entries.append((f"{root_prefix}/LICENSE", (PLUGIN_DIR / "LICENSE").read_bytes(), 0o644))

    for field, binary_path in supplied:
        if not binary_path.is_file():
            raise ValueError(f"Missing binary for {field}: {binary_path}")
        code_path = _validate_relative_code_path(field, manifest[field])
        entries.append((f"{root_prefix}/{code_path}", binary_path.read_bytes(), 0o755))

    asset_name = f"{BUNDLE_UUID}-{version}.streamDeckPlugin"
    output_path = args.output / asset_name
    write_deterministic_sd_zip(entries, output_path)

    sha = digest_file(output_path)
    output_path.with_name(asset_name + ".sha256").write_text(
        f"{sha}  {asset_name}\n", encoding="utf-8", newline="\n"
    )
    print(output_path)
    return output_path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    cmd_validate = sub.add_parser("validate")
    cmd_validate.add_argument("--tag")
    cmd_validate.set_defaults(
        run=lambda a: print(f"Validated {BUNDLE_UUID} {validate(a.tag)[0]}")
    )

    cmd_package = sub.add_parser("package")
    cmd_package.add_argument("--tag")
    cmd_package.add_argument("--windows-binary", type=Path)
    cmd_package.add_argument("--macos-binary", type=Path)
    cmd_package.add_argument("--linux-binary", type=Path)
    cmd_package.add_argument("--output", type=Path, required=True)
    cmd_package.set_defaults(run=package)

    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
