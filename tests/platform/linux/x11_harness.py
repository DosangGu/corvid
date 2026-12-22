"""Shared Linux X11 window manager and process-tree lifecycle helpers."""
from pathlib import Path
import subprocess
import sys
import time

COMMON_DIR = Path(__file__).resolve().parents[1] / "common"
if str(COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(COMMON_DIR))

from scenario import terminate_process_tree


def _parse_window_id(window):
    return int(str(window), 0)


def _query_window_id(query):
    result = subprocess.run(["xdotool", query], capture_output=True, text=True, timeout=5)
    output = result.stdout.strip()
    return int(output) if result.returncode == 0 and output.isdecimal() else None


def activate_window(window, *, timeout=10.0, retry_interval=0.3):
    """Activate an X11 window with bounded retries until it holds active and keyboard focus."""
    target = _parse_window_id(window)
    deadline = time.monotonic() + timeout
    next_request = 0.0
    while True:
        active = _query_window_id("getactivewindow")
        focused = _query_window_id("getwindowfocus")
        if active == target and focused == target:
            return
        now = time.monotonic()
        if now >= deadline:
            tree = subprocess.run(["xwininfo", "-root", "-tree"], capture_output=True, text=True, timeout=5).stdout
            raise AssertionError(
                f"Timed out activating X11 window {target:#x} "
                f"(active={hex(active) if active is not None else None}, "
                f"focus={hex(focused) if focused is not None else None}):\n{tree}"
            )
        if now >= next_request:
            subprocess.run(["xdotool", "windowactivate", str(window)], check=True, timeout=5)
            next_request = now + retry_interval
        time.sleep(0.05)


def stop_process(process, *, timeout=10.0, label=None):
    """Terminate a process and its entire descendant tree, escalating to SIGKILL on timeout."""
    if process is None or process.poll() is not None:
        return
    terminate_process_tree(process.pid, process=process, timeout=timeout, label=label)


def managed_process(stack, args, *, env=None, timeout=10.0, label=None, **kwargs):
    """Launch a process in its own session and register tree-aware teardown on `stack`."""
    child = subprocess.Popen(args, env=env, start_new_session=True, **kwargs)
    stack.callback(stop_process, child, timeout=timeout, label=label or str(args[0]))
    return child


def openbox_session(stack, env, *, timeout=5.0, wait_ewmh=True, ewmh_timeout=10.0):
    """Launch an isolated `openbox --sm-disable` instance and register SIGKILL-safe teardown."""
    manager = managed_process(
        stack,
        ["openbox", "--sm-disable"],
        env=env,
        timeout=timeout,
        label="openbox",
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if wait_ewmh:
        deadline = time.monotonic() + ewmh_timeout
        while time.monotonic() < deadline:
            if manager.poll() is not None:
                raise AssertionError(f"Openbox exited with {manager.returncode}")
            supported = subprocess.check_output(
                ["xprop", "-root", "_NET_SUPPORTED"], text=True, timeout=5
            )
            if "_NET_ACTIVE_WINDOW" in supported:
                return manager
            time.sleep(0.1)
        raise AssertionError("Openbox did not register window activation support")
    return manager
