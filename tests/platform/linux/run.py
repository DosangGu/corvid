#!/usr/bin/env python3
"""Run Corvid's Linux platform tests with local builds or release assets."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
COMMON = HERE.parent / "common"
for _path in (str(COMMON), str(HERE)):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from harness import AGENT_DECK_TESTS, ROOT
from registry import CaseSpec, build_parser, cargo_test_command, is_release, select_cases

SPECS = (
    CaseSpec("desktop-fonts", "desktop"),
    CaseSpec("desktop-standalone-daemon", "desktop", needs_build=True),
    CaseSpec("desktop-paste", "desktop", needs_binaries=True),
    CaseSpec("desktop-lifecycle", "desktop", needs_binaries=True),
    CaseSpec("desktop-direct", "desktop", needs_binaries=True),
    CaseSpec("desktop-title-ssh", "desktop", needs_build=True),
    CaseSpec("desktop-remote-update", "desktop", needs_build=True),
    CaseSpec("deck-window", "agent-deck", needs_binaries=True),
    CaseSpec("deck-focus", "agent-deck", needs_build=True),
    CaseSpec("deck-ui", "agent-deck"),
    CaseSpec("tui-pty-tty", "runtime", needs_build=True),
    CaseSpec("tui-pty-full", "runtime", needs_build=True),
    CaseSpec("tui-cross-version-compat", "runtime", needs_build=True),
    CaseSpec("tui-ssh-lifecycle", "runtime", needs_build=True),
)

SUITES = {
    "feature": ("desktop-fonts", "desktop-standalone-daemon", "tui-pty-tty"),
    "smoke": ("desktop-paste", "deck-window"),
    "qualify": (
        "desktop-title-ssh",
        "desktop-lifecycle",
        "desktop-direct",
        "desktop-standalone-daemon",
        "desktop-remote-update",
        "deck-window",
        "deck-focus",
        "deck-ui",
    ),
}

XVFB_SCREEN = ("xvfb-run", "-a", "-s", "-screen 0 1280x1024x24")


def _require_xvfb():
    if not shutil.which("xvfb-run"):
        raise SystemExit(
            "install Xvfb and the Linux platform dependencies listed in "
            "docs/contributing/ci-and-validation.md"
        )


def run_case(case, *, build, assets, artifacts, target, release):
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    env = dict(os.environ, CORVID_UI_FAILURE_SCREENSHOT=str(screenshot), XDG_SESSION_TYPE="x11")
    env.pop("WAYLAND_DISPLAY", None)

    if case == "tui-pty-tty":
        subprocess.run([sys.executable, COMMON / "pty_interactive.py", "--tty-only", build / "corvid"],
                       cwd=ROOT, env=env, check=True)
        return
    if case == "tui-pty-full":
        subprocess.run([sys.executable, COMMON / "pty_interactive.py", build / "corvid"],
                       cwd=ROOT, env=env, check=True)
        return
    if case == "tui-cross-version-compat":
        subprocess.run([sys.executable, HERE / "test_cross_version_compat.py", "--build", build],
                       cwd=ROOT, env=env, check=True)
        return
    if case == "tui-ssh-lifecycle":
        subprocess.run([sys.executable, HERE / "test_ssh_lifecycle.py", build / "corvid"],
                       cwd=ROOT, env=env, check=True)
        return
    if case == "desktop-title-ssh":
        cmd = [sys.executable, HERE / "test_title_ssh.py", "--binary", build / "corvid"]
        if target:
            cmd += ["--target", target]
        if release:
            cmd.append("--release")
        subprocess.run(cmd, cwd=ROOT, env=env, check=True)
        return

    _require_xvfb()
    if case == "desktop-fonts":
        cmd = cargo_test_command("corvid-desktop", ("--test", "desktop_symbols"),
                                 target=target, release=release)
        subprocess.run(["xvfb-run", "-a", *cmd], cwd=ROOT, env=env, check=True)
        return
    if case == "desktop-remote-update":
        cmd = [sys.executable, HERE / "test_remote_update.py", "--build", build]
        if target:
            cmd += ["--target", target]
        if release:
            cmd.append("--release")
        if dest := env.get("CORVID_REMOTE_UPDATE_SCREENSHOT"):
            cmd += ["--screenshot", dest]
        subprocess.run(["xvfb-run", "-a", *cmd], cwd=ROOT, env=env, check=True)
        return
    if case == "deck-ui":
        with tempfile.TemporaryDirectory(prefix="cv-grid-", dir=Path.home()) as runtime:
            os.chmod(runtime, 0o700)
            env["XDG_RUNTIME_DIR"] = runtime
            if build:
                env["CORVID_UI_DECK_BINARY"] = str(build / "corvid-agent-deck")
            cmd = cargo_test_command(
                "corvid-agent-deck-ui",
                ("--test", "linux_deck", "--", "--nocapture", "--test-threads=1"),
                target=target, release=release, features="platform-tests",
            )
            subprocess.run([*XVFB_SCREEN, *cmd], cwd=ROOT, env=env, check=True)
        return
    if case == "deck-focus":
        args = [AGENT_DECK_TESTS / "linux/test_deck_focus.py", "--build", build,
                "--failure-screenshot", screenshot]
        if dest := env.get("CORVID_DECK_TOOLTIP_SCREENSHOT"):
            args += ["--tooltip-screenshot", dest]
    elif case == "deck-window":
        script = AGENT_DECK_TESTS / "linux/test_deck_window.py"
        args = [script, "--build", build] if build else [script, assets]
    elif case == "desktop-direct":
        script = HERE / "test_desktop_direct.py"
        args = [script, "--build", build] if build else [script, assets]
    else:
        script = HERE / "test_desktop.py"
        args = [script, "--build", build] if build else [script, assets]
        if case == "desktop-paste":
            args.append("--paste-only")
        elif case == "desktop-standalone-daemon":
            args.append("--standalone-daemon")
    subprocess.run([*XVFB_SCREEN, sys.executable, *args], cwd=ROOT, env=env, check=True)


def main(argv=None):
    parser = build_parser(__doc__, "linux")
    args = parser.parse_args(argv)
    cases = select_cases(parser, args, SPECS, SUITES)
    if cases is None:
        return
    build = args.build.resolve() if args.build else None
    assets = args.assets.resolve() if args.assets else None
    artifacts = args.artifacts.resolve()
    release = is_release(args)
    for case in cases:
        print(f"RUN {case}", flush=True)
        directory = artifacts / case
        directory.mkdir(parents=True, exist_ok=True)
        run_case(case, build=build, assets=assets, artifacts=directory,
                 target=args.target, release=release)


if __name__ == "__main__":
    main()
