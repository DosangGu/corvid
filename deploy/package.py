#!/usr/bin/env python3
"""Assemble release assets from previously built, revision-matched runtimes."""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parent.parent
LINUX = "x86_64-unknown-linux-musl"
WINDOWS = "x86_64-pc-windows-msvc"
DESKTOP_LINUX = "x86_64-unknown-linux-gnu"
MACOS = "aarch64-apple-darwin"
LINUX_ARM64 = "aarch64-unknown-linux-musl"
WINDOWS_ARM64 = "aarch64-pc-windows-msvc"
DESKTOP_LINUX_ARM64 = "aarch64-unknown-linux-gnu"
LINUX_TARGETS = (LINUX, LINUX_ARM64)
WINDOWS_TARGETS = (WINDOWS, WINDOWS_ARM64)
RUNTIME_TARGETS = (*LINUX_TARGETS, *WINDOWS_TARGETS, MACOS)
DESKTOP_TARGETS = (DESKTOP_LINUX, DESKTOP_LINUX_ARM64, *WINDOWS_TARGETS, MACOS)


def identity():
    inputs = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo", "assets", "crates", "plugins", "spikes", "deploy"]
    changes = subprocess.check_output(
        ["git", "-c", "core.safecrlf=false", "status", "--porcelain", "--untracked-files=normal", "--", *inputs],
        cwd=ROOT, text=True,
    )
    if changes:
        raise ValueError("Commit the build inputs before packaging a release")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    return version, revision


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8", newline="\n")


def copy(source, destination, executable=False):
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)
    destination.chmod(0o755 if executable else 0o644)


def validate_runtime_binary(binary, target, version, program):
    reported = subprocess.check_output([str(binary), "--version"], text=True).strip()
    if reported != f"{program} {version}":
        raise ValueError("Runtime version differs from the workspace")
    if not 0 < binary.stat().st_size <= 32 * 1024 * 1024:
        raise ValueError("Runtime exceeds the daemon transfer limit")
    if target in LINUX_TARGETS:
        headers = subprocess.check_output(["readelf", "--wide", "--program-headers", str(binary)], text=True)
        dynamic = subprocess.check_output(["readelf", "--wide", "--dynamic", str(binary)], text=True)
        if " INTERP " in headers or "(NEEDED)" in dynamic:
            raise ValueError("Linux runtime must be statically linked")


def runtime_identity(target, version, revision):
    return {"schema_version": 1, "target": target, "version": version, "source_revision": revision}


def record_runtime(binary, metadata, target, version, revision):
    write_json(metadata, {
        **runtime_identity(target, version, revision),
        "size": binary.stat().st_size,
        "sha256": digest(binary),
    })


def runtime(args):
    version, revision = identity()
    binary = args.binary.resolve()
    validate_runtime_binary(binary, args.target, version, "corvid")
    name = "corvid.exe" if args.target in WINDOWS_TARGETS else "corvid"
    output = args.output / name
    copy(binary, output, True)
    record_runtime(output, args.output / "manifest.json", args.target, version, revision)

    daemon = args.daemon.resolve()
    validate_runtime_binary(daemon, args.target, version, "corvidd")
    name = "corvidd.exe" if args.target in WINDOWS_TARGETS else "corvidd"
    output = args.output / name
    copy(daemon, output, True)
    record_runtime(output, args.output / "daemon-manifest.json", args.target, version, revision)

    if args.ai_agents is not None:
        ai_agents = args.ai_agents.resolve()
        validate_runtime_binary(ai_agents, args.target, version, "corvid-ai-agents")
        name = "corvid-ai-agents.exe" if args.target in WINDOWS_TARGETS else "corvid-ai-agents"
        output = args.output / name
        copy(ai_agents, output, True)
        record_runtime(output, args.output / "ai-agents-manifest.json", args.target, version, revision)

    if args.code_guide is not None:
        code_guide = args.code_guide.resolve()
        validate_runtime_binary(code_guide, args.target, version, "corvid-code-guide")
        name = "corvid-code-guide.exe" if args.target in WINDOWS_TARGETS else "corvid-code-guide"
        output = args.output / name
        copy(code_guide, output, True)
        record_runtime(output, args.output / "code-guide-manifest.json", args.target, version, revision)

    if args.guide_cli is not None:
        guide_cli = args.guide_cli.resolve()
        validate_runtime_binary(guide_cli, args.target, version, "corvid-guide")
        name = "corvid-guide.exe" if args.target in WINDOWS_TARGETS else "corvid-guide"
        output = args.output / name
        copy(guide_cli, output, True)
        record_runtime(output, args.output / "guide-cli-manifest.json", args.target, version, revision)


def build_plugin_archive(plugin_dir, binary, target, destination, extra_binaries=None):
    manifest_path = plugin_dir / "plugin.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    plugin_id = manifest["id"]
    entrypoint = manifest["entrypoint"]
    bin_name = entrypoint["windows"] if target in WINDOWS_TARGETS else entrypoint["unix"]
    entries = [
        (bin_name, binary, 0o755),
        ("plugin.json", manifest_path, 0o644),
    ]
    for extra_name, extra_path in (extra_binaries or ()):
        entries.append((extra_name, extra_path, 0o755))
    license_path = plugin_dir / "LICENSE"
    if license_path.is_file():
        entries.append(("LICENSE", license_path, 0o644))
    members = sorted(entries, key=lambda item: item[0])
    destination.parent.mkdir(parents=True, exist_ok=True)
    with gzip.GzipFile(destination, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as archive:
            for name, source, mode in members:
                info = tarfile.TarInfo(name=name)
                data = source.read_bytes()
                info.size = len(data)
                info.mode = mode
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                archive.addfile(info, io.BytesIO(data))
    return plugin_id


def daemon_asset_name(target, version):
    suffix = ".exe" if target in WINDOWS_TARGETS else ""
    return f"corvidd-{version}-{target}{suffix}"


def daemon_asset(args):
    version, revision = identity()
    binary = args.binary.resolve()
    validate_runtime_binary(binary, args.target, version, "corvidd")
    output = args.output / daemon_asset_name(args.target, version)
    copy(binary, output, True)
    record_runtime(output, output.with_name(output.name + ".provenance.json"),
                   args.target, version, revision)


def verify_runtime_file(binary, metadata, target, version, revision):
    manifest = json.loads(metadata.read_text(encoding="utf-8"))
    expected = runtime_identity(target, version, revision)
    if any(manifest.get(key) != value for key, value in expected.items()):
        raise ValueError(f"Runtime identity mismatch: {binary}")
    if (not 0 < manifest["size"] <= 32 * 1024 * 1024
            or manifest["size"] != binary.stat().st_size or manifest["sha256"] != digest(binary)):
        raise ValueError(f"Runtime integrity mismatch: {binary}")
    return binary


def verify_runtime(directory, target, version, revision):
    binary = directory / ("corvid.exe" if target in WINDOWS_TARGETS else "corvid")
    return verify_runtime_file(binary, directory / "manifest.json", target, version, revision)


def package(args):
    version, revision = identity()
    windows = args.target in WINDOWS_TARGETS
    macos = args.target == MACOS
    valid_targets = RUNTIME_TARGETS if args.product == "tui" else DESKTOP_TARGETS
    if args.target not in valid_targets:
        raise ValueError(f"Unsupported {args.product} target: {args.target}")
    native_target = args.target.replace("-linux-gnu", "-linux-musl")
    native = verify_runtime(args.runtime, native_target, version, revision)
    suffix = ".exe" if windows else ""
    daemon = verify_runtime_file(args.runtime / f"corvidd{suffix}", args.runtime / "daemon-manifest.json",
                                 native_target, version, revision)
    extension = "zip" if windows else "tar.gz"
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="corvid-package-") as temporary:
        stage = Path(temporary)
        copy(native, stage / f"corvid{suffix}", True)
        copy(daemon, stage / daemon.name, True)
        copy(ROOT / "LICENSE", stage / "LICENSE")
        if windows:
            copy(args.build / "corvid-launch.exe", stage / "corvid-launch.exe", True)
            copy(ROOT / "assets/icons/corvid.ico", stage / "corvid.ico")
        if args.product == "tui":
            ai_manifest = args.runtime / "ai-agents-manifest.json"
            if ai_manifest.exists():
                ai_binary = verify_runtime_file(args.runtime / f"corvid-ai-agents{suffix}", ai_manifest,
                                                native_target, version, revision)
                copy(ai_binary, stage / "plugins" / "ai-agents" / f"corvid-ai-agents{suffix}", True)
                copy(ROOT / "plugins/ai-agents/plugin.json", stage / "plugins" / "ai-agents" / "plugin.json")
                copy(ROOT / "LICENSE-GPL-3.0", stage / "LICENSE-GPL-3.0")
                copy(ROOT / "plugins/ai-agents/LICENSE", stage / "plugins" / "ai-agents" / "LICENSE")
            code_guide_manifest = args.runtime / "code-guide-manifest.json"
            if code_guide_manifest.exists():
                cg_binary = verify_runtime_file(args.runtime / f"corvid-code-guide{suffix}", code_guide_manifest,
                                                native_target, version, revision)
                copy(cg_binary, stage / "plugins" / "code-guide" / f"corvid-code-guide{suffix}", True)
                copy(ROOT / "plugins/code-guide/plugin.json", stage / "plugins" / "code-guide" / "plugin.json")
                copy(ROOT / "LICENSE-GPL-3.0", stage / "LICENSE-GPL-3.0")
                copy(ROOT / "plugins/code-guide/LICENSE", stage / "plugins" / "code-guide" / "LICENSE")
            guide_cli_manifest = args.runtime / "guide-cli-manifest.json"
            if guide_cli_manifest.exists():
                gc_binary = verify_runtime_file(args.runtime / f"corvid-guide{suffix}", guide_cli_manifest,
                                                native_target, version, revision)
                copy(gc_binary, stage / f"corvid-guide{suffix}", True)
        if args.product == "desktop":
            copy(ROOT / "LICENSE-GPL-3.0", stage / "LICENSE-GPL-3.0")
            copy(ROOT / "assets/fonts/STIX-OFL.txt", stage / "STIX-OFL.txt")
            for icon_extension in ["svg", "png"]:
                copy(ROOT / f"assets/icons/corvid.{icon_extension}", stage / f"icons/corvid.{icon_extension}")
            if not windows and not macos:
                copy(ROOT / "deploy/linux/install-desktop.sh", stage / "install-desktop.sh")
            copy(args.build / f"corvid-desktop{suffix}", stage / f"corvid-desktop{suffix}", True)
            copy(args.build / f"corvid-ai-agents{suffix}", stage / "plugins" / "ai-agents" / f"corvid-ai-agents{suffix}", True)
            copy(ROOT / "plugins/ai-agents/plugin.json", stage / "plugins" / "ai-agents" / "plugin.json")
            copy(ROOT / "plugins/ai-agents/LICENSE", stage / "plugins" / "ai-agents" / "LICENSE")
            copy(args.build / f"corvid-agent-deck{suffix}", stage / "plugins" / "agent-deck" / f"corvid-agent-deck{suffix}", True)
            copy(ROOT / "plugins/agent-deck/plugin.json", stage / "plugins" / "agent-deck" / "plugin.json")
            copy(ROOT / "plugins/agent-deck/LICENSE", stage / "plugins" / "agent-deck" / "LICENSE")
            copy(args.build / f"corvid-code-guide{suffix}", stage / "plugins" / "code-guide" / f"corvid-code-guide{suffix}", True)
            copy(ROOT / "plugins/code-guide/plugin.json", stage / "plugins" / "code-guide" / "plugin.json")
            copy(ROOT / "plugins/code-guide/LICENSE", stage / "plugins" / "code-guide" / "LICENSE")
            copy(args.build / f"corvid-code-reader{suffix}", stage / "plugins" / "code-reader" / f"corvid-code-reader{suffix}", True)
            copy(ROOT / "plugins/code-reader/plugin.json", stage / "plugins" / "code-reader" / "plugin.json")
            copy(ROOT / "plugins/code-reader/LICENSE", stage / "plugins" / "code-reader" / "LICENSE")
            guide_cli_build = args.build / f"corvid-guide{suffix}"
            if guide_cli_build.exists():
                copy(guide_cli_build, stage / f"corvid-guide{suffix}", True)
            elif (args.runtime / "guide-cli-manifest.json").exists():
                gc_binary = verify_runtime_file(args.runtime / f"corvid-guide{suffix}",
                                                args.runtime / "guide-cli-manifest.json",
                                                native_target, version, revision)
                copy(gc_binary, stage / f"corvid-guide{suffix}", True)
            if windows:
                copy(args.build / "corvid-desktop-launch.exe", stage / "corvid-desktop-launch.exe", True)
            for target, directory in [
                (LINUX, args.linux_runtime), (LINUX_ARM64, args.linux_arm64_runtime),
                (WINDOWS, args.windows_runtime), (WINDOWS_ARM64, args.windows_arm64_runtime),
                (MACOS, args.macos_runtime),
            ]:
                if directory is None:
                    raise ValueError(f"Desktop requires the {target} runtime")
                suffix_for_target = ".exe" if target in WINDOWS_TARGETS else ""
                metadata = directory / "daemon-manifest.json"
                binary = verify_runtime_file(directory / f"corvidd{suffix_for_target}", metadata,
                                             target, version, revision)
                remote = stage / "daemon" / target
                # The SSH/WSL installer retains the historical managed filename.
                copy(binary, remote / f"corvid{suffix_for_target}", True)
                copy(metadata, remote / "manifest.json")
                remote_plugins = []
                ai_manifest = directory / "ai-agents-manifest.json"
                if ai_manifest.exists():
                    ai_binary = verify_runtime_file(directory / f"corvid-ai-agents{suffix_for_target}", ai_manifest,
                                                    target, version, revision)
                    plugin_dir = ROOT / "plugins/ai-agents"
                    plugin_id = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))["id"]
                    archive_name = f"{plugin_id}.tar.gz"
                    archive_path = remote / "plugins" / archive_name
                    build_plugin_archive(plugin_dir, ai_binary, target, archive_path)
                    remote_plugins.append({
                        "id": plugin_id,
                        "archive": archive_name,
                        "size": archive_path.stat().st_size,
                        "sha256": digest(archive_path),
                    })
                cg_manifest = directory / "code-guide-manifest.json"
                if cg_manifest.exists():
                    cg_binary = verify_runtime_file(directory / f"corvid-code-guide{suffix_for_target}", cg_manifest,
                                                    target, version, revision)
                    extra_bins = []
                    gc_manifest = directory / "guide-cli-manifest.json"
                    if gc_manifest.exists():
                        gc_binary = verify_runtime_file(directory / f"corvid-guide{suffix_for_target}", gc_manifest,
                                                        target, version, revision)
                        extra_bins.append((f"corvid-guide{suffix_for_target}", gc_binary))
                    plugin_dir = ROOT / "plugins/code-guide"
                    plugin_id = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))["id"]
                    archive_name = f"{plugin_id}.tar.gz"
                    archive_path = remote / "plugins" / archive_name
                    build_plugin_archive(plugin_dir, cg_binary, target, archive_path, extra_binaries=extra_bins)
                    remote_plugins.append({
                        "id": plugin_id,
                        "archive": archive_name,
                        "size": archive_path.stat().st_size,
                        "sha256": digest(archive_path),
                    })
                if remote_plugins:
                    write_json(remote / "plugins" / "manifest.json", {
                        **runtime_identity(target, version, revision),
                        "plugins": remote_plugins,
                    })
        write_json(stage / "package.json", {
            "schema_version": 1, "version": version, "source_revision": revision,
            "product": args.product, "target": args.target,
            "update_protocol": 1,
            **({"macos_bundle_update": True, "macos_managed_bundle": True} if macos and args.product == "desktop" else {}),
        })
        if macos and args.product == "desktop":
            import macos_package
            macos_package.app_bundle(stage, version)
        files = sorted(path for path in stage.rglob("*") if path.is_file())
        (stage / "files.sha256").write_text("".join(f"{digest(path)}  {path.relative_to(stage).as_posix()}\n" for path in files), encoding="utf-8", newline="\n")
        archive = args.output / f"corvid-{args.product}-{version}-{args.target}.{extension}"
        files.append(stage / "files.sha256")
        if windows:
            with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as stream:
                for path in files:
                    stream.write(path, path.relative_to(stage).as_posix())
        else:
            with tarfile.open(archive, "w:gz") as stream:
                for path in files:
                    stream.add(path, path.relative_to(stage).as_posix(), recursive=False)
        archive.with_name(archive.name + ".sha256").write_text(f"{digest(archive)}  {archive.name}\n", encoding="utf-8", newline="\n")
        print(archive)


def manifest(args):
    import native_package

    version, revision = identity()
    required = [
        f"corvid-{product}-{version}-{target}.{'zip' if target in WINDOWS_TARGETS else 'tar.gz'}"
        for product, targets in [("tui", RUNTIME_TARGETS), ("desktop", DESKTOP_TARGETS)]
        for target in targets
    ]
    assets = []
    for name in required:
        path = args.output / name
        checksum = path.with_name(name + ".sha256")
        if checksum.read_text().split()[0] != digest(path):
            raise ValueError(f"Package checksum mismatch: {name}")
        if name.endswith(".zip"):
            with zipfile.ZipFile(path) as archive:
                metadata = json.loads(archive.read("package.json"))
        else:
            with tarfile.open(path) as archive:
                metadata = json.load(archive.extractfile("package.json"))
        expected_name = f"corvid-{metadata['product']}-{metadata['version']}-{metadata['target']}"
        if metadata["version"] != version or metadata["source_revision"] != revision or not name.startswith(expected_name + "."):
            raise ValueError(f"Package identity mismatch: {name}")
    for target in WINDOWS_TARGETS:
        required.append(native_package.verify(args.output, version, revision, target))
    import macos_package
    required.append(macos_package.verify(args.output, version, revision))
    for target in RUNTIME_TARGETS:
        name = daemon_asset_name(target, version)
        binary = args.output / name
        verify_runtime_file(binary, binary.with_name(binary.name + ".provenance.json"),
                            target, version, revision)
        required.append(name)
    installers = ["install.sh", "install.ps1"]
    for name in installers:
        copy(ROOT / "deploy" / name, args.output / name)
    for path in sorted(args.output.iterdir()):
        if path.name in required or path.name in installers:
            assets.append({"name": path.name, "size": path.stat().st_size, "sha256": digest(path)})
    write_json(args.output / "release-manifest.json", {
        "schema_version": 1, "version": version, "source_revision": revision, "assets": assets,
    })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    command = sub.add_parser("runtime")
    command.add_argument("--target", choices=RUNTIME_TARGETS, required=True)
    command.add_argument("--binary", type=Path, required=True)
    command.add_argument("--output", type=Path, required=True)
    command.add_argument("--daemon", type=Path, required=True)
    command.add_argument("--ai-agents", type=Path)
    command.add_argument("--code-guide", type=Path)
    command.add_argument("--guide-cli", type=Path)
    command.set_defaults(run=runtime)
    command = sub.add_parser("daemon-asset")
    command.add_argument("--target", choices=RUNTIME_TARGETS, required=True)
    command.add_argument("--binary", type=Path, required=True)
    command.add_argument("--output", type=Path, required=True)
    command.set_defaults(run=daemon_asset)
    command = sub.add_parser("package")
    command.add_argument("--product", choices=["tui", "desktop"], required=True)
    command.add_argument("--target", choices=sorted(set(RUNTIME_TARGETS + DESKTOP_TARGETS)), required=True)
    command.add_argument("--runtime", type=Path, required=True)
    command.add_argument("--linux-runtime", type=Path)
    command.add_argument("--windows-runtime", type=Path)
    command.add_argument("--macos-runtime", type=Path)
    command.add_argument("--linux-arm64-runtime", type=Path)
    command.add_argument("--windows-arm64-runtime", type=Path)
    command.add_argument("--build", type=Path, required=True)
    command.add_argument("--output", type=Path, required=True)
    command.set_defaults(run=package)
    command = sub.add_parser("manifest")
    command.add_argument("--output", type=Path, required=True)
    command.set_defaults(run=manifest)
    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
