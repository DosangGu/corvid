"""Verify Windows Desktop Direct Local mode (no daemon) shell, split click focus, tabs, and Alt+F4 exit."""
import time

from windows.driver import wait_pid_dead


def verify_direct(ui, desktop, window, root, *, desktop_bin, env, state, log, processes):
    def mark(marker, value="$PID"):
        return f"[IO.File]::WriteAllText((Join-Path $env:CORVID_UI_ROOT '{marker}'), [string]({value}))"

    def wait_pid(marker, excluded=()):
        path = root / marker
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            ui.submit(window, mark(marker), clear=True)
            time.sleep(1.2)
            if path.is_file() and path.read_text().strip().isdigit():
                val = int(path.read_text().strip())
                if val not in excluded:
                    return val
        raise AssertionError(f"Direct PowerShell did not write {marker}")

    print("CHECK Direct initial PowerShell & variable", flush=True)
    w, h = ui.window_size(window)
    p1_marker = root / "pid1"
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        assert desktop.poll() is None, f"Direct Desktop exited with status {desktop.returncode}"
        ui.submit(window, "$val='direct1'; " + mark("pid1"), clear=True)
        time.sleep(1.2)
        if p1_marker.is_file() and p1_marker.read_text().strip().isdigit():
            pid1 = int(p1_marker.read_text().strip())
            break
    else:
        raise AssertionError("Direct initial PowerShell did not start")

    print("CHECK Direct split right & mouse click focus", flush=True)
    ui.keys(window, "leader", "p", "r")
    pid2 = wait_pid("pid2", excluded=(pid1,))

    ui.click(window, w // 4, h // 2)
    left = root / "left-click"
    ui.submit(window, mark("left-click"))
    deadline = time.monotonic() + 8
    while not (left.is_file() and left.read_text().strip() == str(pid1)):
        if time.monotonic() >= deadline:
            observed = left.read_text().strip() if left.is_file() else None
            raise AssertionError(
                f"Left pane click did not focus pid1 (expected={pid1}, observed={observed!r})"
            )
        time.sleep(0.05)

    ui.click(window, w * 3 // 4, h // 2)
    right = root / "right-click"
    ui.submit(window, mark("right-click"))
    deadline = time.monotonic() + 8
    while not (right.is_file() and right.read_text().strip() == str(pid2)):
        if time.monotonic() >= deadline:
            observed = right.read_text().strip() if right.is_file() else None
            raise AssertionError(
                f"Right pane click did not focus pid2 (expected={pid2}, observed={observed!r})"
            )
        time.sleep(0.05)

    print("CHECK Direct new tab & tab switch isolation", flush=True)
    ui.keys(window, "leader", "t", "n")
    pid3 = wait_pid("pid3", excluded=(pid1, pid2))

    ui.keys(window, "leader", "t", "h", "return")
    ui.click(window, w // 4, h // 2)
    retained = root / "retained"
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        ui.submit(window, mark("retained", "$val"), clear=True)
        time.sleep(0.8)
        if retained.is_file() and retained.read_text().strip() == "direct1":
            break
    else:
        raise AssertionError("Direct first tab did not retain $val")

    print("CHECK Direct SC_CLOSE exits cleanly and terminates child shells", flush=True)
    # TODO: allow Alt+F4 to close Corvid Desktop windows on Windows
    ui.syscommand(window, 0xF060)  # SC_CLOSE
    assert desktop.wait(timeout=15) == 0, "Windows Direct Desktop failed on SC_CLOSE"
    for child_pid in (pid1, pid2, pid3):
        wait_pid_dead(child_pid)
