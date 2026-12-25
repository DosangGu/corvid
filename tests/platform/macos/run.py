#!/usr/bin/env python3
"""Run Corvid's macOS platform tests with local builds or release assets."""
from contextlib import ExitStack
from pathlib import Path
import subprocess
import sys

HERE = Path(__file__).resolve().parent
COMMON = HERE.parent / "common"
for _path in (str(COMMON), str(HERE.parent)):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from harness import ROOT, binaries, fixture_directory
from registry import CaseSpec, build_parser, cargo_test_command, is_release, select_cases
from scenario import run_case, run_deck_case, run_direct_case

SPECS = (
    CaseSpec("desktop-fonts", "desktop"),
    CaseSpec("dock-update", "desktop", needs_build=True),
    CaseSpec("tui-control", "runtime"),
    CaseSpec("tui-pty-tty", "runtime", needs_build=True),
    CaseSpec("desktop-paste", "desktop", needs_binaries=True),
    CaseSpec("desktop-lifecycle", "desktop", needs_binaries=True),
    CaseSpec("desktop-direct", "desktop", needs_binaries=True),
    CaseSpec("deck-window", "agent-deck", needs_binaries=True),
    CaseSpec("deck-focus", "agent-deck", needs_binaries=True),
    CaseSpec("dmg-windows", "desktop", needs_assets=True),
)

SUITES = {
    "feature": ("desktop-fonts", "dock-update", "tui-control"),
    "smoke": ("desktop-paste", "deck-window"),
    "qualify": ("tui-pty-tty", "dock-update", "desktop-lifecycle", "desktop-direct"),
}


def run_cases(cases, *, build, assets, artifacts, target, release):
    from macos.driver import Desktop, bundle_desktop
    from macos.test_desktop_paste import verify_paste

    for case in cases:
        print(f"RUN {case}", flush=True)
        if case == "desktop-fonts":
            cmd = cargo_test_command("corvid-desktop", ("--test", "desktop_symbols", "--test", "macos_text"),
                                     target=target, release=release)
            subprocess.run(cmd, cwd=ROOT, check=True)
            continue
        if case == "tui-control":
            cmd = cargo_test_command("corvid-tui", ("--test", "control"),
                                     target=target, release=release)
            subprocess.run(cmd, cwd=ROOT, check=True)
            continue
        if case == "tui-pty-tty":
            subprocess.run([sys.executable, COMMON / "pty_interactive.py", "--tty-only", build / "corvid"],
                           cwd=ROOT, check=True)
            continue
        if case == "dock-update":
            subprocess.run([sys.executable, HERE / "test_dock_update.py", "--relaunch-binary", build / "corvid-desktop"],
                           cwd=ROOT, check=True)
            continue
        if case == "dmg-windows":
            from macos.test_dmg_windows import check
            check(assets)
            continue

        # Corvid checks Unix socket directory ownership and permissions.
        with ExitStack() as stack:
            root = stack.enter_context(fixture_directory(Path.home()))
            paths = binaries(stack, "Darwin", build, assets, root)
            if build and case in ("desktop-lifecycle", "desktop-direct", "deck-window", "deck-focus"):
                cli, desktop, deck = paths
                paths = bundle_desktop(cli, desktop, deck, root)
            ui = Desktop(root)
            with ui.ascii_input_source():
                if case == "desktop-direct":
                    run_direct_case(root, artifacts / case, paths, ui)
                elif case in ("deck-window", "deck-focus"):
                    run_deck_case(case, root, artifacts / case, paths, ui)
                else:
                    run_case(case, root, artifacts / case, paths, ui, verify_paste)


def main(argv=None):
    parser = build_parser(__doc__, "macos")
    args = parser.parse_args(argv)
    cases = select_cases(parser, args, SPECS, SUITES)
    if cases is None:
        return
    build = args.build.resolve() if args.build else None
    assets = args.assets.resolve() if args.assets else None
    run_cases(
        cases,
        build=build,
        assets=assets,
        artifacts=args.artifacts.resolve(),
        target=args.target,
        release=is_release(args),
    )


if __name__ == "__main__":
    main()
