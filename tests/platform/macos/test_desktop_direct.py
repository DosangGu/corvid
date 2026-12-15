"""Verify macOS Desktop Direct Local mode (no daemon) shell, split click focus, tabs, Cmd+W cleanup, and on_reopen."""
import os
import shlex
import subprocess
import time

from scenario import expect_shell_output, wait_for


def wait_pid_dead(pid, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        except PermissionError:
            return
        time.sleep(0.1)
    raise AssertionError(f"Direct PTY child pid {pid} did not exit after closing window")


def verify_direct(ui, desktop, window, root, *, desktop_bin, env, state, log, processes):
    def read_int(marker):
        return int(marker.read_text(encoding="utf-8").strip())

    print("CHECK Direct initial shell & variable", flush=True)
    p1_marker = root / "direct-pid-1"
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        assert desktop.poll() is None, f"Direct Desktop exited with {desktop.returncode}"
        try:
            ui.submit(window, f'val=direct1; printf %s $$ > {shlex.quote(str(p1_marker))}', clear=True)
        except subprocess.CalledProcessError:
            time.sleep(0.2)
            continue
        time.sleep(0.5)
        if p1_marker.is_file() and p1_marker.read_text().strip().isdigit():
            pid1 = read_int(p1_marker)
            break
    else:
        raise AssertionError("Direct initial shell did not start")

    print("CHECK Direct split right & mouse click focus", flush=True)
    width, height = ui.window_size(window)
    ui.keys(window, "leader", "p", "r")
    p2_marker = root / "direct-pid-2"
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        ui.submit(window, f'printf %s $$ > {shlex.quote(str(p2_marker))}', clear=True)
        time.sleep(0.8)
        if p2_marker.is_file() and p2_marker.read_text().strip().isdigit():
            pid2 = read_int(p2_marker)
            if pid2 != pid1:
                break
    else:
        raise AssertionError("Direct split right pane did not start a separate shell")

    ui.click(window, width // 4, height // 2)
    left_click = root / "direct-left-click"
    ui.submit(window, f'printf %s $$ > {shlex.quote(str(left_click))}')
    wait_for("direct-left-click", lambda: left_click.is_file() and left_click.read_text() == str(pid1), desktop)

    ui.click(window, width * 3 // 4, height // 2)
    right_click = root / "direct-right-click"
    ui.submit(window, f'printf %s $$ > {shlex.quote(str(right_click))}')
    wait_for("direct-right-click", lambda: right_click.is_file() and right_click.read_text() == str(pid2), desktop)

    print("CHECK Direct new tab & tab switch isolation", flush=True)
    ui.keys(window, "leader", "t", "n")
    p3_marker = root / "direct-pid-3"
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        ui.submit(window, f'printf %s $$ > {shlex.quote(str(p3_marker))}', clear=True)
        time.sleep(0.8)
        if p3_marker.is_file() and p3_marker.read_text().strip().isdigit():
            pid3 = read_int(p3_marker)
            if pid3 not in (pid1, pid2):
                break
    else:
        raise AssertionError("Direct new tab did not start a separate shell")

    ui.keys(window, "leader", "t", "h", "return")
    ui.click(window, width // 4, height // 2)
    retained = root / "direct-retained"
    expect_shell_output(
        ui, desktop, window, retained,
        f'printf %s "$val" > {shlex.quote(str(retained))}',
        "direct1",
        probe=True,
    )

    print("CHECK Direct Cmd+W terminates direct PTYs, on_reopen opens fresh shell, Cmd+Q exits", flush=True)
    ui.keys(window, "close-window")
    wait_for("zero Direct windows after Cmd+W", lambda: len(ui.windows(desktop.pid)) == 0, desktop)
    assert desktop.poll() is None, "macOS Desktop exited after closing Direct window"
    for child_pid in (pid1, pid2, pid3):
        wait_pid_dead(child_pid)

    ui.reopen(desktop.pid)
    win2 = wait_for("reopened Direct window", lambda: ui.window(desktop.pid), desktop)
    p4_marker = root / "direct-pid-4"
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        assert desktop.poll() is None, f"Direct Desktop exited with {desktop.returncode}"
        try:
            ui.submit(win2, f'printf %s $$ > {shlex.quote(str(p4_marker))}', clear=True)
        except subprocess.CalledProcessError:
            time.sleep(0.2)
            continue
        time.sleep(0.5)
        if p4_marker.is_file() and p4_marker.read_text().strip().isdigit():
            pid4 = read_int(p4_marker)
            if pid4 not in (pid1, pid2, pid3):
                break
    else:
        raise AssertionError("Reopened Direct window did not start a fresh shell")

    ui.keys(win2, "quit")
    assert desktop.wait(timeout=15) == 0, "macOS Direct Desktop failed to quit"
    wait_pid_dead(pid4)
