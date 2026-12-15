#!/usr/bin/env python3
"""Run Agent Deck plugin UI tests with local builds or release assets."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[3]
for _path in (str(ROOT / "tests/ui"), str(ROOT / "deploy"), str(HERE)):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from harness import binaries, fixture_directory, isolated_env, windows_machine

SMOKE = {
    "Linux": ("deck-window",),
    "Windows": (),
    "Darwin": ("deck-window",),
}
CASES = {
    "Linux": ("deck-window", "deck-focus", "deck-ui"),
    "Windows": ("deck-window", "deck-tray", "deck-focus", "deck-ui"),
    "Darwin": ("deck-window", "deck-focus"),
}


def linux(case, build, assets, artifacts, *, target=None):
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    env = dict(os.environ, CORVID_UI_FAILURE_SCREENSHOT=str(screenshot), XDG_SESSION_TYPE="x11")
    env.pop("WAYLAND_DISPLAY", None)
    if case == "deck-ui":
        with tempfile.TemporaryDirectory(prefix="cv-grid-", dir=Path.home()) as runtime:
            os.chmod(runtime, 0o700)
            env["XDG_RUNTIME_DIR"] = runtime
            if build:
                env["CORVID_UI_DECK_BINARY"] = str(build / "corvid-agent-deck")
            command = ["xvfb-run", "-a", "-s", "-screen 0 1280x1024x24",
                       "cargo", "test", "--locked"]
            if target:
                command += ["--target", target]
            command += ["-p", "corvid-agent-deck-ui", "--features", "ui-tests",
                        "--test", "linux_deck", "--", "--nocapture", "--test-threads=1"]
            subprocess.run(command, cwd=ROOT, env=env, check=True)
        return
    if case == "deck-focus":
        args = [HERE / "linux_deck_focus.py", "--build", build,
                "--failure-screenshot", screenshot]
        if destination := env.get("CORVID_DECK_TOOLTIP_SCREENSHOT"):
            args += ["--tooltip-screenshot", destination]
    else:
        args = [HERE / "linux_deck_window.py", "--build", build] if build else [
            HERE / "linux_deck_window.py", assets,
        ]
    subprocess.run(["xvfb-run", "-a", "-s", "-screen 0 1280x1024x24", sys.executable, *args],
                   env=env, check=True)


def run_native_case(case, root, artifacts, paths, ui):
    from scenario import (
        competing_desktop,
        open_deck_from_desktop,
        running,
        terminate_process_tree,
        wait_for,
    )

    cli, desktop, _ = paths
    artifacts.mkdir(parents=True, exist_ok=True)
    state = root / "c"
    env = isolated_env(root, include_runtime=True)
    if case == "deck-focus":
        from deck_focus_fixture import agent_environment
        if os.name == "nt":
            from windows_deck_focus import launch_agents, verify_focus
        else:
            from macos_deck_focus import launch_agents, verify_focus

        env = agent_environment(cli, root, env)
    log_path = artifacts / "process.log"
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    with log_path.open("wb") as log, running([cli, "daemon", "--state-dir", root / "d"],
                                             env, root, log, children=True) as daemon:
        wait_for("fixture daemon", lambda: subprocess.run([cli, "control", "ping"], env=env,
                 capture_output=True, timeout=5).returncode == 0, daemon)
        window = None
        deck_window = None
        with ExitStack() as processes:
            try:
                if case == "deck-focus":
                    names = launch_agents(cli, env, root, daemon)
                command = [desktop, "--state-dir", state]
                app = processes.enter_context(running(command, env, root, log,
                                                      children=(os.name != "nt")))
                window = wait_for("Desktop window", lambda: ui.window(app.pid), app)
                if case == "deck-focus":
                    if os.name == "nt":
                        deck = open_deck_from_desktop(ui, app, window)
                        deck_window = deck
                        deck_pid = ui.window_pid(deck)
                        processes.callback(
                            subprocess.run,
                            ["taskkill.exe", "/t", "/f", "/pid", str(deck_pid)],
                            capture_output=True,
                            timeout=10,
                        )
                        verify_focus(ui, app, window, deck, root,
                                     cli=cli, env=env, names=names)
                        with competing_desktop(ui, cli, desktop, root / "other", env, log) as other:
                            verify_focus(ui, app, window, deck, root,
                                         cli=cli, env=env, names=names, other=other)
                    else:
                        deck_pid = int(open_deck_from_desktop(ui, app, window)[0])
                        processes.callback(terminate_process_tree, deck_pid)
                        verify_focus(ui, app, window, deck_pid, root,
                                     cli=cli, env=env, names=names)
                        with competing_desktop(ui, cli, desktop, root / "other", env, log) as other:
                            verify_focus(ui, app, window, deck_pid, root,
                                         cli=cli, env=env, names=names, other=other)
                elif case == "deck-window":
                    shortcuts = ui.agent_deck_shortcuts() if os.name == "nt" else None
                    window = open_deck_from_desktop(ui, app, window)
                    if os.name != "nt":
                        processes.callback(terminate_process_tree, int(window[0]))
                    if os.name == "nt":
                        assert ui.agent_deck_shortcuts() == shortcuts
            except Exception:
                if window:
                    try:
                        ui.screenshot(window, screenshot)
                    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                        print(f"Could not capture fixture window: {error}", flush=True)
                if deck_window:
                    try:
                        ui.screenshot(deck_window, artifacts / "deck-failure.png")
                    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                        print(f"Could not capture Deck window: {error}", flush=True)
                raise
    print(f"PASS {case}", flush=True)


def stage_windows_build(build, root, paths):
    if ((build / "plugins/agent-deck/plugin.json").is_file()
            and (build / "plugins/ai-agents/plugin.json").is_file()):
        return paths
    staged = root / "bin"
    staged.mkdir(exist_ok=True)
    for name in ("corvid.exe", "corvidd.exe", "corvid-desktop.exe"):
        shutil.copy2(build / name, staged / name)
    for folder, binary in (("agent-deck", "corvid-agent-deck.exe"),
                           ("ai-agents", "corvid-ai-agents.exe")):
        plugin_dir = staged / "plugins" / folder
        plugin_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / "plugins" / folder / "plugin.json", plugin_dir / "plugin.json")
        shutil.copy2(build / binary, plugin_dir / binary)
    return (
        staged / "corvid.exe",
        staged / "corvid-desktop.exe",
        staged / "plugins/agent-deck/corvid-agent-deck.exe",
    )


def native(system, cases, build, assets, artifacts, *, target=None):
    if system == "Darwin":
        from macos.driver import Desktop, bundle_desktop
    else:
        from windows.driver import Desktop

    # Corvid checks Unix socket directory ownership and permissions.
    parent = Path.home() if system == "Darwin" else None
    for case in cases:
        print(f"RUN {case}", flush=True)
        with ExitStack() as stack:
            root = stack.enter_context(fixture_directory(parent))
            paths = binaries(stack, system, build, assets, root)
            if build and system == "Darwin" and case in ("deck-window", "deck-focus"):
                cli, desktop, deck = paths
                paths = bundle_desktop(cli, desktop, deck, root)
            elif build and system == "Windows" and case in ("deck-window", "deck-focus"):
                paths = stage_windows_build(build, root, paths)
            if case in ("deck-tray", "deck-ui"):
                env = dict(os.environ, CORVID_UI_DECK_BINARY=str(paths[2]))
                test_name = "windows_tray" if case == "deck-tray" else "windows_deck"
                command = ["cargo", "test", "--locked"]
                if target:
                    command += ["--target", target]
                if not build or build.name == "release":
                    command.append("--release")
                command += ["-p", "corvid-agent-deck-ui", "--features", "ui-tests",
                            "--test", test_name, "--", "--nocapture"]
                if case == "deck-ui":
                    command.append("--test-threads=1")
                subprocess.run(command, cwd=ROOT, env=env, check=True)
                continue
            ui = Desktop(root) if system == "Darwin" else Desktop()
            run_native_case(case, root, artifacts / case, paths, ui)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--build", type=Path, help="directory containing built executables")
    source.add_argument("--assets", type=Path, help="directory containing release packages")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--suite", choices=["smoke", "full"], default="smoke")
    selection.add_argument("--case", help="run one scenario on the current platform")
    selection.add_argument("--list", action="store_true", help="list cases on the current platform")
    parser.add_argument("--artifacts", type=Path, default=ROOT / "target/ui-tests/agent-deck")
    parser.add_argument("--target", help="Cargo target triple for Rust UI tests")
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
    if args.case in ("deck-focus", "deck-ui") and system == "Linux" and not args.build:
        parser.error(f"{args.case} requires --build")
    if system == "Linux" and not shutil.which("xvfb-run"):
        parser.error("install Xvfb and the Linux UI dependencies listed in docs/contributing/ci-and-validation.md")
    build = args.build.resolve() if args.build else None
    assets = args.assets.resolve() if args.assets else None
    cases = (args.case,) if args.case else SMOKE[system] if args.suite == "smoke" else CASES[system]
    if not args.case and args.suite == "smoke" and system == "Windows" and windows_machine() == "x86_64":
        cases = ("deck-window",)
    if not args.case:
        cases = tuple(case for case in cases
                      if case not in ("deck-focus", "deck-ui") or system != "Linux" or build)
    if not cases:
        print(f"SKIP Agent Deck UI smoke on {system} (no interactive foreground activation)", flush=True)
        return
    artifacts = args.artifacts.resolve()
    if system != "Linux":
        native(system, cases, build, assets, artifacts, target=args.target)
        return
    for case in cases:
        print(f"RUN {case}", flush=True)
        directory = artifacts / case
        directory.mkdir(parents=True, exist_ok=True)
        linux(case, build, assets, directory, target=args.target)


if __name__ == "__main__":
    main()
