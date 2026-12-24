"""Shared environment, asset, and path helpers for Desktop and plugin UI tests."""
from contextlib import contextmanager
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import zipfile

WINDOWS_ERROR_DIR_NOT_EMPTY = 145

COMMON_DIR = Path(__file__).resolve().parent
PLATFORM_DIR = COMMON_DIR.parent
ROOT = PLATFORM_DIR.parents[1]
DEPLOY = ROOT / "deploy"
AGENT_DECK_TESTS = ROOT / "plugins/agent-deck/tests/platform"
for _path in (str(PLATFORM_DIR), str(COMMON_DIR), str(DEPLOY)):
    if _path not in sys.path:
        sys.path.insert(0, _path)


def unique_asset(directory, pattern):
    matches = list(directory.glob(pattern))
    if len(matches) != 1:
        raise ValueError(f"Expected one {pattern} in {directory}, found {len(matches)}")
    return matches[0]


def windows_machine():
    import winreg

    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE,
                        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment") as key:
        architecture, _ = winreg.QueryValueEx(key, "PROCESSOR_ARCHITECTURE")
    return {"AMD64": "x86_64", "ARM64": "aarch64"}[architecture.upper()]


def binaries(stack, system, build, assets, root):
    suffix = ".exe" if system == "Windows" else ""
    extracted = root / "package"
    if build:
        payload = deck = build
    elif system == "Windows":
        machine = windows_machine()
        archive = unique_asset(assets, f"corvid-desktop-*-{machine}-pc-windows-msvc.zip")
        with zipfile.ZipFile(archive) as stream:
            stream.extractall(extracted)
        payload = extracted
        deck = extracted / "plugins/agent-deck"
    else:
        from macos.test_dmg_windows import attach_dmg, detach_dmg
        dmg = unique_asset(assets, "corvid-desktop-*-aarch64-apple-darwin.dmg")
        attach_dmg(dmg, extracted)
        stack.callback(detach_dmg, extracted)
        app = extracted / "Corvid.app/Contents"
        payload = app / "MacOS"
        deck = app / "Helpers/Corvid Agent Deck.app/Contents/MacOS"
    return (payload / f"corvid{suffix}", payload / f"corvid-desktop{suffix}",
            deck / f"corvid-agent-deck{suffix}")


def _is_retryable_windows_cleanup_error(error):
    return isinstance(error, PermissionError) or (
        isinstance(error, OSError)
        and getattr(error, "winerror", None) == WINDOWS_ERROR_DIR_NOT_EMPTY
    )


def kill_windows_process_tree(pid, *, timeout=10.0):
    flags = (
        {"creationflags": subprocess.CREATE_NO_WINDOW}
        if hasattr(subprocess, "CREATE_NO_WINDOW")
        else {}
    )
    try:
        subprocess.run(
            ["taskkill.exe", "/t", "/f", "/pid", str(pid)],
            capture_output=True,
            timeout=timeout,
            **flags,
        )
    except (OSError, subprocess.SubprocessError):
        pass


def _finish_process(process, *, timeout, drain):
    if drain:
        return process.communicate(timeout=timeout)
    return process.wait(timeout=timeout)


def stop_process_tree(process, *, timeout=15.0, drain=False):
    if process.poll() is None:
        if os.name == "nt":
            kill_windows_process_tree(process.pid, timeout=min(timeout, 10.0))
            if process.poll() is None:
                try:
                    process.terminate()
                except OSError:
                    pass
        else:
            try:
                process.terminate()
            except ProcessLookupError:
                pass
    try:
        return _finish_process(process, timeout=timeout, drain=drain)
    except subprocess.TimeoutExpired:
        if os.name == "nt":
            kill_windows_process_tree(process.pid, timeout=min(timeout, 10.0))
        try:
            process.kill()
        except OSError:
            pass
        return _finish_process(process, timeout=timeout, drain=drain)


@contextmanager
def fixture_directory(parent=None, *, prefix="cvui-", timeout=10.0):
    directory = tempfile.TemporaryDirectory(prefix=prefix, dir=parent)
    try:
        yield Path(directory.name)
    finally:
        deadline = time.monotonic() + timeout
        while True:
            try:
                directory.cleanup()
                break
            except OSError as error:
                # Stopped Windows descendants (such as corvidd.exe -> corvid-ai-agents.exe)
                # can hold executable image locks or delete-pending handles briefly after exit.
                if (
                    os.name != "nt"
                    or not _is_retryable_windows_cleanup_error(error)
                    or time.monotonic() >= deadline
                ):
                    raise
                time.sleep(0.1)


def isolated_env(root, *, include_runtime=True):
    local = root / "local"
    local.mkdir(exist_ok=True)
    env = dict(os.environ, HOME=str(root), USERPROFILE=str(root), LOCALAPPDATA=str(local),
               APPDATA=str(local), CORVID_VIEW_STATE_DIR=str(root / "v"), CORVID_UI_ROOT=str(root))
    if include_runtime:
        env["CORVID_RUNTIME_DIR"] = str(root / "r")
    else:
        env.pop("CORVID_RUNTIME_DIR", None)
    if os.name != "nt":
        env.update(SHELL="/bin/sh", ENV="/dev/null", LC_ALL="en_US.UTF-8")
    else:
        env["COMSPEC"] = "powershell.exe"
    return env
