#!/usr/bin/env python3
"""Run core Corvid Desktop UI tests with local builds or release assets."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from harness import ROOT, binaries, fixture_directory, windows_machine

SMOKE = {
    "Linux": ("desktop-paste",),
    "Windows": ("desktop-window",),
    "Darwin": ("desktop-paste",),
}
CASES = {
    "Linux": (*SMOKE["Linux"], "desktop-lifecycle", "desktop-direct"),
    "Windows": (*SMOKE["Windows"], "desktop-paste", "desktop-lifecycle", "desktop-direct"),
    "Darwin": (*SMOKE["Darwin"], "desktop-lifecycle", "desktop-direct", "dmg-windows"),
}


def linux(case, build, assets, artifacts):
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    env = dict(os.environ, CORVID_UI_FAILURE_SCREENSHOT=str(screenshot), XDG_SESSION_TYPE="x11")
    env.pop("WAYLAND_DISPLAY", None)
    if case == "desktop-direct":
        args = [HERE / "linux/test_desktop_direct.py", "--build", build] if build else [
            HERE / "linux/test_desktop_direct.py", assets,
        ]
    else:
        args = [HERE / "linux/test_desktop.py", "--build", build] if build else [
            HERE / "linux/test_desktop.py", assets,
        ]
        if case == "desktop-paste":
            args += ["--paste-only"]
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x1024x24", sys.executable, *args], env=env, check=True)


def native(system, cases, build, assets, artifacts):
    from scenario import run_case, run_direct_case

    if system == "Darwin":
        from macos.driver import Desktop, bundle_desktop
        from macos.test_desktop_paste import verify_paste
    else:
        from windows.driver import Desktop
        from windows.test_desktop_paste import verify_paste

    # Corvid checks Unix socket directory ownership and permissions.
    parent = Path.home() if system == "Darwin" else None
    for case in cases:
        print(f"RUN {case}", flush=True)
        if case == "dmg-windows":
            from macos.test_dmg_windows import check
            check(assets)
            continue
        with ExitStack() as stack:
            root = stack.enter_context(fixture_directory(parent))
            paths = binaries(stack, system, build, assets, root)
            if build and system == "Darwin" and case in ("desktop-lifecycle", "desktop-direct"):
                cli, desktop, deck = paths
                paths = bundle_desktop(cli, desktop, deck, root)
            ui = Desktop(root) if system == "Darwin" else Desktop()
            if case == "desktop-direct":
                run_direct_case(root, artifacts / case, paths, ui)
            else:
                run_case(case, root, artifacts / case, paths, ui, verify_paste)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--build", type=Path, help="directory containing built executables")
    source.add_argument("--assets", type=Path, help="directory containing release packages")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--suite", choices=["smoke", "full"], default="smoke")
    selection.add_argument("--case", help="run one scenario on the current platform")
    selection.add_argument("--list", action="store_true", help="list cases on the current platform")
    parser.add_argument("--artifacts", type=Path, default=ROOT / "target/ui-tests")
    args = parser.parse_args()
    system = platform.system()
    if system not in CASES:
        parser.error(f"unsupported platform {system}")
    if args.list:
        print(*CASES[system], sep="\n")
        return
    if not (args.build or args.assets):
        parser.error("provide --build or --assets")
    if args.case and args.case not in CASES[system]:
        parser.error(f"unknown case for {system}: {args.case}; available: {', '.join(CASES[system])}")
    if args.case == "dmg-windows" and not args.assets:
        parser.error("dmg-windows requires --assets")
    if system == "Linux" and not shutil.which("xvfb-run"):
        parser.error("install Xvfb and the Linux UI dependencies listed in docs/contributing/ci-and-validation.md")
    build = args.build.resolve() if args.build else None
    assets = args.assets.resolve() if args.assets else None
    cases = (args.case,) if args.case else SMOKE[system] if args.suite == "smoke" else CASES[system]
    if not args.case and args.suite == "smoke" and system == "Windows" and windows_machine() == "x86_64":
        cases = ("desktop-paste",)
    # The full suite expands with the checks supported by the selected input.
    if not args.case:
        cases = tuple(case for case in cases if case != "dmg-windows" or assets)
    artifacts = args.artifacts.resolve()
    if system != "Linux":
        native(system, cases, build, assets, artifacts)
        return
    for case in cases:
        print(f"RUN {case}", flush=True)
        directory = artifacts / case
        directory.mkdir(parents=True, exist_ok=True)
        linux(case, build, assets, directory)


if __name__ == "__main__":
    main()
