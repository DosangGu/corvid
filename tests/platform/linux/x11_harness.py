"""Shared Linux X11 window manager and process-tree lifecycle helpers."""
from pathlib import Path
import subprocess
import sys
import time

COMMON_DIR = Path(__file__).resolve().parents[1] / "common"
if str(COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(COMMON_DIR))

from scenario import terminate_process_tree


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
