#!/usr/bin/env python3
"""Run Corvid's Windows platform tests with local builds or release assets."""
from contextlib import ExitStack
import os
from pathlib import Path
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
COMMON = HERE.parent / "common"
for _path in (str(COMMON), str(HERE.parent)):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from harness import ROOT, binaries, fixture_directory, windows_machine
from registry import CaseSpec, build_parser, cargo_test_command, is_release, select_cases
from scenario import run_case, run_deck_case, run_direct_case

SPECS = (
    CaseSpec("desktop-fonts", "desktop"),
    CaseSpec("desktop-direct-unit", "desktop"),
    CaseSpec("conpty-daemon", "runtime"),
    CaseSpec("desktop-window", "desktop", needs_binaries=True),
    CaseSpec("desktop-paste", "desktop", needs_binaries=True),
    CaseSpec("desktop-lifecycle", "desktop", needs_binaries=True),
    CaseSpec("desktop-direct", "desktop", needs_binaries=True),
    CaseSpec("deck-window", "agent-deck", needs_binaries=True),
    CaseSpec("deck-focus", "agent-deck", needs_binaries=True),
    CaseSpec("deck-tray", "agent-deck"),
    CaseSpec("deck-ui", "agent-deck"),
)


def stage_windows_build(build, root, paths):
    staged = root / "staged"
    staged.mkdir()
    for path in (*paths[:2], build / "corvidd.exe"):
        shutil.copy2(path, staged / path.name)
    for folder, binary in (("agent-deck", "corvid-agent-deck.exe"),
                           ("ai-agents", "corvid-ai-agents.exe")):
        source = build / binary
        if source.is_file():
            plugin_dir = staged / "plugins" / folder
            plugin_dir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / "plugins" / folder / "plugin.json", plugin_dir / "plugin.json")
            shutil.copy2(source, plugin_dir / binary)
    return (
        staged / "corvid.exe",
        staged / "corvid-desktop.exe",
        staged / "plugins/agent-deck/corvid-agent-deck.exe",
    )


def suites_for_machine():
    machine = windows_machine() if os.name == "nt" else "x86_64"
    if machine == "x86_64":
        smoke = ("desktop-paste",)
        qualify = ("desktop-lifecycle", "desktop-direct")
    else:
        smoke = ("desktop-window",)
        qualify = ()
    return {
        "feature": ("conpty-daemon", "desktop-fonts", "desktop-direct-unit"),
        "smoke": smoke,
        "qualify": qualify,
    }


def run_cases(cases, *, build, assets, artifacts, target, release):
    if not cases:
        print("SKIP Windows UI qualification (no interactive foreground activation on this architecture)",
              flush=True)
        return

    from windows.driver import Desktop
    from windows.test_desktop_paste import verify_paste

    for case in cases:
        print(f"RUN {case}", flush=True)
        if case == "desktop-fonts":
            cmd = cargo_test_command("corvid-desktop", ("--test", "desktop_symbols", "--test", "windows_text"),
                                     target=target, release=release)
            subprocess.run(cmd, cwd=ROOT, check=True)
            continue
        if case == "desktop-direct-unit":
            cmd = cargo_test_command("corvid-desktop", ("--bin", "corvid-desktop", "terminal::session::direct"),
                                     target=target, release=release)
            subprocess.run(cmd, cwd=ROOT, check=True)
            continue
        if case == "conpty-daemon":
            cmd = cargo_test_command("corvid-tui", ("--test", "windows_daemon"),
                                     target=target, release=release)
            subprocess.run(cmd, cwd=ROOT, check=True)
            continue

        with ExitStack() as stack:
            root = stack.enter_context(fixture_directory(None))
            if case in ("deck-tray", "deck-ui"):
                env = dict(os.environ)
                if build or assets:
                    paths = binaries(stack, "Windows", build, assets, root)
                    env["CORVID_UI_DECK_BINARY"] = str(paths[2])
                test_name = "windows_tray" if case == "deck-tray" else "windows_deck"
                extra = ["--test", test_name, "--", "--nocapture"]
                if case == "deck-ui":
                    extra.append("--test-threads=1")
                cmd = cargo_test_command("corvid-agent-deck-ui", extra,
                                         target=target, release=release, features="platform-tests")
                subprocess.run(cmd, cwd=ROOT, env=env, check=True)
                continue

            paths = binaries(stack, "Windows", build, assets, root)
            if build and case in ("deck-window", "deck-focus"):
                paths = stage_windows_build(build, root, paths)
            ui = Desktop()
            if case == "desktop-direct":
                run_direct_case(root, artifacts / case, paths, ui)
            elif case in ("deck-window", "deck-focus"):
                run_deck_case(case, root, artifacts / case, paths, ui)
            else:
                run_case(case, root, artifacts / case, paths, ui, verify_paste)


def main(argv=None):
    parser = build_parser(__doc__, "windows")
    args = parser.parse_args(argv)
    cases = select_cases(parser, args, SPECS, suites_for_machine())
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
