"""Desktop and Deck scenarios driven through native window and keyboard events."""
from contextlib import ExitStack, contextmanager
import os
import subprocess
import sys
import time

from harness import managed_process, terminate_process_tree


def wait_for(description, probe, process, timeout=25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if (status := process.poll()) is not None:
            raise AssertionError(f"{description}: process exited with status {status}")
        if result := probe():
            return result
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {description}")


@contextmanager
def running(command, env, root, log, *, children=False):
    # Detached Windows subprocesses pin their current directory until they exit.
    cwd = root.parent if os.name == "nt" else root
    with managed_process(
        command,
        env=env,
        cwd=cwd,
        stdout=log,
        stderr=log,
        children=children,
    ) as process:
        yield process


def expect_shell_output(ui, desktop, window, marker, command, expected, *, probe=False):
    def received():
        return marker.is_file() and marker.read_text(encoding="utf-8") == expected

    if not probe:
        ui.submit(window, command)
        wait_for(marker.name, received, desktop)
        return

    # An input route can be published before the shell accepts commands.
    def ready():
        if received():
            return True
        ui.submit(window, command, clear=True)
        time.sleep(1)

    wait_for(f"keyboard acknowledgement for {marker.name}", ready, desktop)


@contextmanager
def competing_desktop(ui, cli, desktop, root, env, log):
    root.mkdir()
    local = root / "local"
    local.mkdir(exist_ok=True)
    state = root / "c"
    env = dict(env, HOME=str(root), USERPROFILE=str(root), LOCALAPPDATA=str(local),
               APPDATA=str(local), CORVID_RUNTIME_DIR=str(root / "r"),
               CORVID_VIEW_STATE_DIR=str(root / "v"))
    with ExitStack() as processes:
        daemon = processes.enter_context(running([cli, "daemon", "--state-dir", root / "d"],
                                                 env, root, log, children=True))
        wait_for("competing Desktop daemon", lambda: subprocess.run(
            [cli, "control", "ping"], env=env, capture_output=True, timeout=5
        ).returncode == 0, daemon)
        other = processes.enter_context(running([desktop, "--state-dir", state], env, root, log,
                                                children=True))
        wait_for("competing Desktop window", lambda: ui.window(other.pid), other)
        yield other


def open_deck_from_desktop(ui, app, window, *, deck_executable=None):
    def find_deck():
        if deck_executable is not None and os.name != "nt":
            return ui.deck_window(executable=deck_executable)
        return ui.deck_window()

    if deck := find_deck():
        return deck
    for _ in range(8):
        if app.poll() is not None:
            raise AssertionError(f"Desktop exited with status {app.returncode}")
        ui.run_command(window, "Agents")
        for _ in range(40):
            if app.poll() is not None:
                raise AssertionError(f"Desktop exited with status {app.returncode}")
            if deck := find_deck():
                return deck
            time.sleep(0.1)
        ui.keys(window, "escape")
        time.sleep(0.1)
    details = f"\nVisible windows:\n{ui.dump_windows()}" if hasattr(ui, "dump_windows") else ""
    raise AssertionError(f"Agent Deck did not open from Desktop{details}")


def run_case(case, root, artifacts, paths, ui, verify_paste):
    from harness import isolated_env

    cli, desktop, deck_bin = paths
    artifacts.mkdir(parents=True, exist_ok=True)
    state = root / "c"
    env = isolated_env(root, include_runtime=True)
    log_path = artifacts / "process.log"
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    with log_path.open("wb") as log, running([cli, "daemon", "--state-dir", root / "d"],
                                             env, root, log, children=True) as daemon:
        wait_for("fixture daemon", lambda: subprocess.run([cli, "control", "ping"], env=env,
                 capture_output=True, timeout=5).returncode == 0, daemon)
        window = None
        with ExitStack() as processes:
            try:
                command = [desktop, "--state-dir", state]
                app = processes.enter_context(running(command, env, root, log,
                                                      children=True))
                window = wait_for("Desktop window", lambda: ui.window(app.pid), app)
                if case == "desktop-paste":
                    verify_paste(ui, app, window, root, cli=cli, env=env)
                elif case == "desktop-lifecycle":
                    if os.name == "nt":
                        from windows.test_desktop_lifecycle import verify_lifecycle
                    else:
                        from macos.test_desktop_lifecycle import verify_lifecycle

                    verify_lifecycle(
                        ui,
                        app,
                        window,
                        root,
                        cli=cli,
                        desktop_bin=desktop,
                        env=env,
                        state=state,
                        log=log,
                        processes=processes,
                    )
            except Exception:
                if window:
                    try:
                        ui.screenshot(window, screenshot)
                    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                        print(f"Could not capture fixture window: {error}", flush=True)
                raise
    print(f"PASS {case}", flush=True)


def run_direct_case(root, artifacts, paths, ui):
    from harness import isolated_env

    _, desktop, _ = paths
    artifacts.mkdir(parents=True, exist_ok=True)
    state = root / "c"
    env = isolated_env(root, include_runtime=False)
    log_path = artifacts / "process.log"
    screenshot = artifacts / "failure.png"
    screenshot.unlink(missing_ok=True)
    with log_path.open("wb") as log, ExitStack() as processes:
        window = None
        try:
            app = processes.enter_context(running([desktop, "--state-dir", state], env, root, log,
                                                  children=True))
            window = wait_for("Direct Desktop window", lambda: ui.window(app.pid), app)
            if os.name == "nt":
                from windows.test_desktop_direct import verify_direct
            else:
                from macos.test_desktop_direct import verify_direct
            verify_direct(ui, app, window, root, desktop_bin=desktop, env=env,
                          state=state, log=log, processes=processes)
        except Exception:
            if window:
                try:
                    ui.screenshot(window, screenshot)
                except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                    print(f"Could not capture fixture window: {error}", flush=True)
            raise
    print("PASS desktop-direct", flush=True)


def run_deck_case(case, root, artifacts, paths, ui):
    from harness import AGENT_DECK_TESTS, isolated_env, kill_windows_process_tree
    import sys

    cli, desktop, deck_bin = paths
    artifacts.mkdir(parents=True, exist_ok=True)
    state = root / "c"
    env = isolated_env(root, include_runtime=True)
    if case == "deck-focus":
        for extra in (
            str(AGENT_DECK_TESTS / "common"),
            str(AGENT_DECK_TESTS / ("windows" if os.name == "nt" else "macos")),
        ):
            if extra not in sys.path:
                sys.path.insert(0, extra)
        from deck_focus_fixture import agent_environment
        from test_deck_focus import launch_agents, verify_focus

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
                                                      children=True))
                window = wait_for("Desktop window", lambda: ui.window(app.pid), app)
                if case == "deck-focus":
                    if os.name == "nt":
                        deck = open_deck_from_desktop(ui, app, window)
                        deck_window = deck
                        deck_pid = ui.window_pid(deck)
                        processes.callback(kill_windows_process_tree, deck_pid, timeout=10)
                        verify_focus(ui, app, window, deck, root,
                                     cli=cli, env=env, names=names)
                        with competing_desktop(ui, cli, desktop, root / "other", env, log) as other:
                            verify_focus(ui, app, window, deck, root,
                                         cli=cli, env=env, names=names, other=other)
                    else:
                        deck_pid = int(open_deck_from_desktop(ui, app, window, deck_executable=deck_bin)[0])
                        processes.callback(terminate_process_tree, deck_pid)
                        verify_focus(ui, app, window, deck_pid, root,
                                     cli=cli, env=env, names=names)
                        with competing_desktop(ui, cli, desktop, root / "other", env, log) as other:
                            verify_focus(ui, app, window, deck_pid, root,
                                         cli=cli, env=env, names=names, other=other)
                elif case == "deck-window":
                    shortcuts = ui.agent_deck_shortcuts() if os.name == "nt" else None
                    window = open_deck_from_desktop(ui, app, window, deck_executable=deck_bin)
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
