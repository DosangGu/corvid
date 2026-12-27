"""Verify Windows Desktop scrollback, wheel protocols, chords, mouse, tabs/panes, TUI attach, titlebar controls, settings/plugins, and window lifecycle."""
from contextlib import contextmanager
import json
import re
import subprocess
import sys
import time

from scenario import expect_shell_output, running, wait_for


@contextmanager
def _tui_attach_session(cli, env, root, *arguments):
    from ctypes import (
        POINTER,
        Structure,
        WinDLL,
        WinError,
        addressof,
        byref,
        c_size_t,
        c_void_p,
        create_string_buffer,
        create_unicode_buffer,
        sizeof,
    )
    from ctypes import wintypes as W
    import threading

    class COORD(Structure):
        _fields_ = [("X", W.SHORT), ("Y", W.SHORT)]

    class STARTUPINFOW(Structure):
        _fields_ = [
            ("cb", W.DWORD),
            ("lpReserved", W.LPWSTR),
            ("lpDesktop", W.LPWSTR),
            ("lpTitle", W.LPWSTR),
            ("dwX", W.DWORD),
            ("dwY", W.DWORD),
            ("dwXSize", W.DWORD),
            ("dwYSize", W.DWORD),
            ("dwXCountChars", W.DWORD),
            ("dwYCountChars", W.DWORD),
            ("dwFillAttribute", W.DWORD),
            ("dwFlags", W.DWORD),
            ("wShowWindow", W.WORD),
            ("cbReserved2", W.WORD),
            ("lpReserved2", POINTER(W.BYTE)),
            ("hStdInput", W.HANDLE),
            ("hStdOutput", W.HANDLE),
            ("hStdError", W.HANDLE),
        ]

    class STARTUPINFOEXW(Structure):
        _fields_ = [
            ("StartupInfo", STARTUPINFOW),
            ("lpAttributeList", c_void_p),
        ]

    class PROCESS_INFORMATION(Structure):
        _fields_ = [
            ("hProcess", W.HANDLE),
            ("hThread", W.HANDLE),
            ("dwProcessId", W.DWORD),
            ("dwThreadId", W.DWORD),
        ]

    kernel = WinDLL("kernel32", use_last_error=True)
    kernel.CreatePipe.argtypes = [POINTER(W.HANDLE), POINTER(W.HANDLE), c_void_p, W.DWORD]
    kernel.CreatePipe.restype = W.BOOL
    kernel.CreatePseudoConsole.argtypes = [COORD, W.HANDLE, W.HANDLE, W.DWORD, POINTER(c_void_p)]
    kernel.CreatePseudoConsole.restype = W.LONG
    kernel.ClosePseudoConsole.argtypes = [c_void_p]
    kernel.ClosePseudoConsole.restype = None
    kernel.InitializeProcThreadAttributeList.argtypes = [c_void_p, W.DWORD, W.DWORD, POINTER(c_size_t)]
    kernel.InitializeProcThreadAttributeList.restype = W.BOOL
    kernel.UpdateProcThreadAttribute.argtypes = [
        c_void_p, W.DWORD, c_size_t, c_void_p, c_size_t, c_void_p, POINTER(c_size_t),
    ]
    kernel.UpdateProcThreadAttribute.restype = W.BOOL
    kernel.DeleteProcThreadAttributeList.argtypes = [c_void_p]
    kernel.DeleteProcThreadAttributeList.restype = None
    kernel.CreateProcessW.argtypes = [
        W.LPCWSTR, W.LPWSTR, c_void_p, c_void_p, W.BOOL, W.DWORD,
        c_void_p, W.LPCWSTR, c_void_p, POINTER(PROCESS_INFORMATION),
    ]
    kernel.CreateProcessW.restype = W.BOOL
    kernel.ReadFile.argtypes = [W.HANDLE, c_void_p, W.DWORD, POINTER(W.DWORD), c_void_p]
    kernel.ReadFile.restype = W.BOOL
    kernel.WriteFile.argtypes = [W.HANDLE, c_void_p, W.DWORD, POINTER(W.DWORD), c_void_p]
    kernel.WriteFile.restype = W.BOOL
    kernel.WaitForSingleObject.argtypes = [W.HANDLE, W.DWORD]
    kernel.WaitForSingleObject.restype = W.DWORD
    kernel.TerminateProcess.argtypes = [W.HANDLE, W.UINT]
    kernel.TerminateProcess.restype = W.BOOL
    kernel.CloseHandle.argtypes = [W.HANDLE]
    kernel.CloseHandle.restype = W.BOOL

    in_r, in_w = W.HANDLE(), W.HANDLE()
    out_r, out_w = W.HANDLE(), W.HANDLE()
    if not kernel.CreatePipe(byref(in_r), byref(in_w), None, 0):
        raise WinError()
    if not kernel.CreatePipe(byref(out_r), byref(out_w), None, 0):
        kernel.CloseHandle(in_r)
        kernel.CloseHandle(in_w)
        raise WinError()

    hpc = c_void_p()
    attr_list = None
    pi = PROCESS_INFORMATION()
    output = bytearray()
    drain_thread = None

    def drain_output():
        buf = create_string_buffer(16384)
        read = W.DWORD()
        while kernel.ReadFile(out_r, buf, len(buf), byref(read), None):
            if read.value == 0:
                break
            output.extend(buf.raw[:read.value])

    try:
        hr = kernel.CreatePseudoConsole(COORD(100, 30), in_r, out_w, 0, byref(hpc))
        if hr != 0:
            raise OSError(f"CreatePseudoConsole failed: {hr:#x}")
        kernel.CloseHandle(in_r)
        in_r = W.HANDLE()
        kernel.CloseHandle(out_w)
        out_w = W.HANDLE()

        size = c_size_t(0)
        kernel.InitializeProcThreadAttributeList(None, 1, 0, byref(size))
        attr_list = (W.BYTE * size.value)()
        if not kernel.InitializeProcThreadAttributeList(attr_list, 1, 0, byref(size)):
            raise WinError()
        if not kernel.UpdateProcThreadAttribute(
            attr_list, 0, 0x00020016, hpc, sizeof(c_void_p), None, None,
        ):
            raise WinError()

        si = STARTUPINFOEXW()
        si.StartupInfo.cb = sizeof(STARTUPINFOEXW)
        si.StartupInfo.dwFlags = 0x00000100  # STARTF_USESTDHANDLES
        si.lpAttributeList = addressof(attr_list)

        env_items = "".join(f"{k}={v}\0" for k, v in env.items()) + "\0"
        env_buf = create_unicode_buffer(env_items)
        cmd_buf = create_unicode_buffer(subprocess.list2cmdline([str(cli), "attach", *arguments]))
        if not kernel.CreateProcessW(
            None, cmd_buf, None, None, False, 0x00080400,
            env_buf, str(root), byref(si), byref(pi),
        ):
            raise WinError()

        drain_thread = threading.Thread(target=drain_output, daemon=True)
        drain_thread.start()

        def write_input(data):
            written = W.DWORD()
            buf = create_string_buffer(data)
            if not kernel.WriteFile(in_w, buf, len(data), byref(written), None):
                raise WinError()

        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if kernel.WaitForSingleObject(pi.hProcess, 0) == 0:
                raise AssertionError(f"TUI attach exited early: {bytes(output[-1000:])!r}")
            if len(output) > 0:
                break
            time.sleep(0.05)
        yield write_input
    finally:
        if pi.hProcess:
            kernel.TerminateProcess(pi.hProcess, 0)
            kernel.WaitForSingleObject(pi.hProcess, 5000)
            kernel.CloseHandle(pi.hProcess)
        if pi.hThread:
            kernel.CloseHandle(pi.hThread)
        if hpc:
            kernel.ClosePseudoConsole(hpc)
        if attr_list is not None:
            kernel.DeleteProcThreadAttributeList(attr_list)
        for handle in (in_r, in_w, out_r, out_w):
            if handle:
                kernel.CloseHandle(handle)
        if drain_thread is not None:
            drain_thread.join(timeout=1)


def verify_lifecycle(ui, desktop, window, root, *, cli, desktop_bin, env, state, log, processes):
    def mark(marker, value="$kept"):
        return f"[IO.File]::WriteAllText((Join-Path $env:CORVID_UI_ROOT '{marker}'), [string]({value}))"

    def expect(marker, command, expected, *, app=desktop, win=window, probe=False):
        expect_shell_output(ui, app, win, root / marker, command, expected, probe=probe)

    def wait_pid(marker, excluded=(), *, app=desktop, win=window):
        path = root / marker
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            ui.submit(win, mark(marker, "$PID"), clear=True)
            time.sleep(0.8)
            if path.is_file() and path.read_text().strip().isdigit():
                val = int(path.read_text().strip())
                if val not in excluded:
                    return val
        raise AssertionError(f"PowerShell did not write {marker} (excluded={excluded})")

    def expect_pid(marker, expected_pid, *, app=desktop, win=window):
        expect(marker, mark(marker, "$PID"), str(expected_pid), app=app, win=win, probe=True)

    def wait_for_clipboard(marker, description, *, copy=False):
        deadline = time.monotonic() + 5
        while True:
            if copy:
                ui.keys(window, "copy")
            text = ui.clipboard_text()
            if marker in text.splitlines():
                return
            assert time.monotonic() < deadline, f"{description}: clipboard tail {text[-500:]!r}"
            time.sleep(0.05)

    manifest = state / "desktop-view" / "windows.json"

    def wait_for_saved_windows(count):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if manifest.is_file():
                data = json.loads(manifest.read_text(encoding="utf-8"))
                if len(data["windows"]) == count:
                    return
            time.sleep(0.1)
        raise AssertionError(f"Desktop did not save {count} windows")

    print("CHECK initial shell & continuity variable", flush=True)
    expect("first", "$kept='preserved'; " + mark("first"), "preserved", probe=True)
    pid1 = wait_pid("pid1")

    print("CHECK scrollback via Win32 wheel + Ctrl+Shift+C", flush=True)
    history_ready = root / "history-ready"
    ui.submit(window, "1..240 | ForEach-Object { 'scroll-row-{0:D3}' -f $_ }; " + mark("history-ready", "'ready'"))
    wait_for("history-ready", lambda: history_ready.is_file() and history_ready.read_text() == "ready", desktop)
    width, height = ui.window_size(window)
    cx, cy = width // 2, height // 2
    ui.scroll(window, cx, cy, 4, count=12)
    time.sleep(0.15)
    ui.keys(window, "home")
    wait_for_clipboard("scroll-row-001", "wheel did not open shell history", copy=True)

    ui.scroll(window, cx, cy, -6, count=60)
    time.sleep(0.25)
    expect("scroll-live", mark("scroll-live", "'live'"), "live", probe=True)

    print("CHECK foreground program scrollback (non-alt-screen)", flush=True)
    program_ready = root / "program-ready"
    program_input = root / "program-input"
    program = root / "reader.py"
    program.write_text(
        "from pathlib import Path\n"
        "print('\\033[2J\\033[H\\033[3J', end='')\n"
        "for row in range(1, 301): print(f'\\033[32magent-{row:03}\\033[0m')\n"
        f"Path({str(program_ready)!r}).write_text('ready')\n"
        f"Path({str(program_input)!r}).write_text(input())\n",
        encoding="utf-8",
    )
    ui.submit(window, f"& '{sys.executable}' -u '{program}'")
    wait_for("program-ready", lambda: program_ready.is_file() and program_ready.read_text() == "ready", desktop)
    wait_for_clipboard("agent-300", "foreground program did not render final row", copy=True)
    ui.scroll(window, cx, cy, 4, count=12)
    time.sleep(0.15)
    ui.keys(window, "home")
    wait_for_clipboard("agent-001", "foreground program scrollback is unreachable", copy=True)
    ui.scroll(window, cx, cy, -6, count=60)
    time.sleep(0.25)
    ui.scroll(window, cx, cy, 3, count=2)
    ui.submit(window, "still-live")
    wait_for("program-input", lambda: program_input.is_file() and program_input.read_text() == "still-live", desktop)

    print("CHECK mouse drag text selection + Ctrl+Shift+C copy", flush=True)
    drag_ready = root / "drag-ready"
    ui.submit(window, "$esc=[char]27; Write-Host -NoNewline \"$esc[2J$esc[HDRAG_SELECT_94821`n\"; " + mark("drag-ready", "'ready'"))
    wait_for("drag-ready", lambda: drag_ready.is_file() and drag_ready.read_text() == "ready", desktop)
    time.sleep(0.15)
    ui.clear_clipboard()
    ui.drag(window, 7, 52, 340, 52)
    wait_for_clipboard("DRAG_SELECT_94821", "drag selection did not copy target text", copy=True)

    print("CHECK alternate-screen wheel protocols (cursor & mouse SGR)", flush=True)
    probe = root / "wheel-probe.py"
    probe.write_text(
        "import ctypes, os, sys\n"
        "from ctypes import wintypes as W\n"
        "from pathlib import Path\n"
        "mode, ready, result = sys.argv[1:]\n"
        "k = ctypes.WinDLL('kernel32', use_last_error=True)\n"
        "h_in, h_out = k.GetStdHandle(-10), k.GetStdHandle(-11)\n"
        "old_in, old_out = W.DWORD(), W.DWORD()\n"
        "k.GetConsoleMode(h_in, ctypes.byref(old_in))\n"
        "k.GetConsoleMode(h_out, ctypes.byref(old_out))\n"
        "k.SetConsoleMode(h_in, 0x0200)\n"
        "k.SetConsoleMode(h_out, 0x0005)\n"
        "try:\n"
        "    os.write(1, b'\\x1b[?1049h' + (b'\\x1b[?1000h\\x1b[?1006h' if mode == 'mouse' else b'\\x1b[?1h'))\n"
        "    Path(ready).write_text('ready')\n"
        "    data = bytearray()\n"
        "    buf = ctypes.create_string_buffer(256)\n"
        "    n = W.DWORD()\n"
        "    while b'!' not in data:\n"
        "        if k.ReadFile(h_in, buf, 256, ctypes.byref(n), None) and n.value:\n"
        "            data.extend(buf.raw[:n.value])\n"
        "    Path(result).write_text(bytes(data).partition(b'!')[0].hex())\n"
        "finally:\n"
        "    os.write(1, b'\\x1b[?1000l\\x1b[?1006l\\x1b[?1l\\x1b[?1049l')\n"
        "    k.SetConsoleMode(h_in, old_in.value)\n"
        "    k.SetConsoleMode(h_out, old_out.value)\n",
        encoding="utf-8",
    )
    for mode in ("cursor", "mouse"):
        ready = root / f"{mode}-ready"
        result = root / f"{mode}-wheel"
        ui.submit(window, f"& '{sys.executable}' '{probe}' {mode} '{ready}' '{result}'")
        wait_for(f"{mode}-ready", lambda: ready.is_file() and ready.read_text() == "ready", desktop)
        time.sleep(0.3)
        ui.scroll(window, cx, cy, 3, count=1)
        time.sleep(0.25)
        ui.scroll(window, cx, cy, -3, count=1)
        time.sleep(0.15)
        ui.keys(window, "bang")
        wait_for(f"{mode}-wheel", lambda: result.is_file() and bool(result.read_text()), desktop)
        data = bytes.fromhex(result.read_text())
        pattern = (rb"(?:\x1bOA)+(?:\x1bOB)+" if mode == "cursor" else
                   rb"(?:\x1b\[<64;\d+;\d+M)+(?:\x1b\[<65;\d+;\d+M)+")
        assert re.fullmatch(pattern, data), f"unexpected {mode} wheel input: {data!r}"

    print("CHECK raw terminal chord forwarding", flush=True)
    chord_probe = root / "chord-probe.py"
    chord_ready = root / "chords-ready"
    chord_marker = root / "terminal-chords"
    chord_probe.write_text(
        "import ctypes, sys\n"
        "from ctypes import wintypes as W\n"
        "from pathlib import Path\n"
        "ready, result = map(Path, sys.argv[1:])\n"
        "k = ctypes.WinDLL('kernel32', use_last_error=True)\n"
        "h_in = k.GetStdHandle(-10)\n"
        "old_in = W.DWORD()\n"
        "k.GetConsoleMode(h_in, ctypes.byref(old_in))\n"
        "k.SetConsoleMode(h_in, 0x0200)\n"
        "data = bytearray()\n"
        "buf = ctypes.create_string_buffer(256)\n"
        "n = W.DWORD()\n"
        "try:\n"
        "    ready.write_text('ready')\n"
        "    while b'\\r' not in data:\n"
        "        if k.ReadFile(h_in, buf, 256, ctypes.byref(n), None) and n.value:\n"
        "            data.extend(buf.raw[:n.value])\n"
        "finally:\n"
        "    k.SetConsoleMode(h_in, old_in.value)\n"
        "result.write_bytes(bytes(data).partition(b'\\r')[0])\n",
        encoding="utf-8",
    )
    ui.submit(window, f"& '{sys.executable}' '{chord_probe}' '{chord_ready}' '{chord_marker}'")
    wait_for("chords-ready", lambda: chord_ready.is_file() and chord_ready.read_text() == "ready", desktop)
    ui.keys(window, "shift-return", "ctrl-home", "shift-delete", "ctrl-shift-x", "ctrl-v", "shift-tab", "return")
    wait_for("terminal-chords", lambda: chord_marker.is_file(), desktop)
    chords = chord_marker.read_bytes()
    # Windows ConPTY may normalize Shift+Delete to ESC [ 3 ~ while Desktop sends ESC [ 3 ; 2 ~.
    assert chords in (
        b"\x1b[13;2u\x1b[1;5H\x1b[3;2~\x1b[120;6u\x16\x1b[Z",
        b"\x1b[13;2u\x1b[1;5H\x1b[3~\x1b[120;6u\x16\x1b[Z",
    ), f"unexpected terminal chords: {chords!r}"

    print("CHECK history search via Command Palette + Ctrl+V + Ctrl+C", flush=True)
    search_ready = root / "search-ready"
    ui.submit(window, "1..75 | ForEach-Object { 'search-item-{0:D3}' -f $_ }; " + mark("search-ready", "'ready'"))
    wait_for("search-ready", lambda: search_ready.is_file() and search_ready.read_text() == "ready", desktop)
    ui.run_command(window, "Search terminal history")
    time.sleep(0.2)
    ui.paste_text(window, "search-item-001")
    wait_for_clipboard("search-item-001", "history search did not locate older row", copy=True)
    ui.keys(window, "escape")

    print("CHECK tabs & panes (create, preview/cancel, reorder, split, click focus, close)", flush=True)
    ui.keys(window, "leader", "t", "n")
    pid2 = wait_pid("pid2", excluded=(pid1,))

    ui.keys(window, "leader", "t", "h", "escape")
    expect_pid("preview-cancel-pid", pid2)

    ui.keys(window, "leader", "t", "lbracket", "escape")
    expect_pid("reorder-left-keeps-pid2", pid2)
    ui.keys(window, "leader", "t", "l", "return")
    expect_pid("reorder-right-neighbor-is-pid1", pid1)
    ui.keys(window, "leader", "t", "h", "return")
    expect_pid("reorder-back-to-pid2", pid2)
    ui.keys(window, "leader", "t", "rbracket", "escape")
    ui.keys(window, "leader", "t", "h", "return")
    expect_pid("reorder-restored-left-is-pid1", pid1)
    ui.keys(window, "leader", "t", "l", "return")
    expect_pid("reorder-restored-right-is-pid2", pid2)

    ui.keys(window, "leader", "p", "r")
    pid3 = wait_pid("pid3", excluded=(pid1, pid2))

    ui.click(window, width // 4, height // 2)
    expect_pid("click-left-pid", pid2)
    ui.click(window, width * 3 // 4, height // 2)
    expect_pid("click-right-pid", pid3)

    ui.keys(window, "leader", "p", "x")
    expect_pid("after-close-right-pid", pid2)

    ui.keys(window, "leader", "p", "d")
    pid4 = wait_pid("pid4", excluded=(pid1, pid2, pid3))
    ui.keys(window, "leader", "p", "k", "return")
    expect_pid("focus-up-pid", pid2)
    ui.keys(window, "leader", "p", "j", "return")
    expect_pid("focus-down-pid", pid4)
    ui.keys(window, "leader", "p", "x")
    expect_pid("after-close-bottom-pid", pid2)

    ui.keys(window, "leader", "t", "h", "return")
    expect_pid("back-to-tab1-pid", pid1)
    expect("first-retained", mark("first-retained"), "preserved", probe=True)

    print("CHECK custom titlebar hit-testing and caption state transitions", flush=True)
    top_hit = ui.hit_test(window, width // 2, 1)
    assert top_hit == 12, f"expected HTTOP (12), got {top_hit}"

    ui.syscommand(window, 0xF030)  # SC_MAXIMIZE
    wait_for("Desktop window to maximize", lambda: ui.is_zoomed(window), desktop)
    ui.syscommand(window, 0xF120)  # SC_RESTORE
    wait_for("Desktop window to restore from maximize", lambda: not ui.is_zoomed(window), desktop)
    ui.syscommand(window, 0xF020)  # SC_MINIMIZE
    wait_for("Desktop window to minimize", lambda: ui.is_iconic(window), desktop)
    ui.restore(window)
    wait_for("Desktop window to restore from minimize", lambda: not ui.is_iconic(window), desktop)

    print("CHECK simultaneous Desktop + TUI attach", flush=True)
    tui_ready = root / "tui-shell-ready"
    tui_marker = root / "tui-input"
    tui_script = root / "tui-probe.py"
    tui_script.write_text(
        "from pathlib import Path\n"
        f"Path({str(tui_ready)!r}).write_text('ready')\n"
        "value = input().strip()\n"
        f"Path({str(tui_marker)!r}).write_text(value)\n"
        "input()\n",
        encoding="utf-8",
    )
    with _tui_attach_session(cli, env, root, "--new-workspace", "TUI", "--",
                             sys.executable, "-u", str(tui_script)) as write_tui:
        wait_for("tui-shell-ready", lambda: tui_ready.is_file() and tui_ready.read_text() == "ready", desktop)
        time.sleep(0.2)
        write_tui(b"tui-ready\r")
        wait_for("tui-input", lambda: tui_marker.is_file() and tui_marker.read_text() == "tui-ready", desktop)
        expect_pid("during-tui-attach", pid1)
    expect_pid("after-tui-detach", pid1)

    print("CHECK Settings & Plugins windows open & Escape close", flush=True)
    for title, cmd in (("Corvid Settings", "Settings"), ("Corvid Plugins", "Plugins")):
        ui.run_command(window, cmd)
        wait_for(f"{title} window",
                 lambda: len(ui.windows(desktop.pid)) == 2 and title in ui.window_titles(desktop.pid),
                 desktop)
        sub = next(h for h in ui.windows(desktop.pid) if h != window)
        ui.keys(sub, "escape")
        wait_for(f"{title} window closed",
                 lambda: (
                     len(ui.windows(desktop.pid)) == 1
                     and title not in ui.window_titles(desktop.pid)
                     and ui.foreground_window() == window
                 ),
                 desktop)

    ui.run_command(window, "Settings")
    wait_for("Corvid Settings window for Alt+F4",
             lambda: (
                 len(ui.windows(desktop.pid)) == 2
                 and "Corvid Settings" in ui.window_titles(desktop.pid)
             ),
             desktop)
    sub = next(h for h in ui.windows(desktop.pid) if h != window)
    ui.keys(sub, "alt-f4")
    wait_for("Corvid Settings window closed with Alt+F4",
             lambda: (
                 len(ui.windows(desktop.pid)) == 1
                 and "Corvid Settings" not in ui.window_titles(desktop.pid)
                 and ui.foreground_window() == window
             ),
             desktop)

    print("CHECK Quit & relaunch shell continuity and window placement restore", flush=True)
    wait_for_saved_windows(1)
    ui.set_window_rect(window, 36, 28, 940, 640)
    time.sleep(0.25)
    saved_rect = ui.window_rect(window)
    ui.run_command(window, "Quit Corvid Desktop")
    try:
        assert desktop.wait(timeout=30) == 0, "Windows Desktop failed while quitting"
    except subprocess.TimeoutExpired as exc:
        raise AssertionError(
            f"Windows Desktop timed out while quitting: windows={ui.windows(desktop.pid)!r}, "
            f"titles={ui.window_titles(desktop.pid)!r}, fg={ui.foreground_pid()!r}"
        ) from exc
    wait_for_saved_windows(1)
    saved_ids = json.loads(manifest.read_text(encoding="utf-8"))["windows"]
    window_placement_path = state / "desktop-view" / "windows" / saved_ids[0] / "placement.json"
    last_placement_path = state / "desktop-view" / "last-placement.json"
    assert window_placement_path.is_file(), f"missing per-window placement file: {window_placement_path}"
    assert last_placement_path.is_file(), f"missing last-placement file: {last_placement_path}"
    saved_placement = json.loads(window_placement_path.read_text(encoding="utf-8"))
    assert saved_placement["schema_version"] == 1
    assert saved_placement["mode"] == "windowed"

    app2 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log, children=True))
    window2 = wait_for("restored Desktop window", lambda: ui.window(app2.pid), app2)
    restored_rect = ui.window_rect(window2)
    for axis, (actual, expected) in zip(("x", "y", "width", "height"), zip(restored_rect, saved_rect)):
        assert abs(actual - expected) <= 24, (
            f"restored window {axis} drifted: saved={saved_rect!r}, restored={restored_rect!r}"
        )
    expect_pid("relaunch-1-pid", pid1, app=app2, win=window2)
    expect("relaunch-1", mark("relaunch-1"), "preserved", app=app2, win=window2, probe=True)

    print("CHECK New window, Alt+F4, SC_CLOSE, and 2-window quit/relaunch preservation", flush=True)
    ui.run_command(window2, "New window")
    wait_for("two Desktop windows", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    extra = next(h for h in ui.windows(app2.pid) if h != window2)
    ui.keys(extra, "alt-f4")
    wait_for("one Desktop window after Alt+F4 on extra", lambda: len(ui.windows(app2.pid)) == 1, app2)
    wait_for_saved_windows(1)
    time.sleep(0.3)

    ui.run_command(window2, "New window")
    wait_for("two Desktop windows before quit", lambda: len(ui.windows(app2.pid)) == 2, app2)
    wait_for_saved_windows(2)
    ui.run_command(window2, "Quit Corvid Desktop")
    try:
        assert app2.wait(timeout=30) == 0, "Windows Desktop failed while quitting with 2 windows"
    except subprocess.TimeoutExpired as exc:
        raise AssertionError(
            f"Windows Desktop timed out while quitting with 2 windows: windows={ui.windows(app2.pid)!r}, "
            f"titles={ui.window_titles(app2.pid)!r}, fg={ui.foreground_pid()!r}"
        ) from exc
    wait_for_saved_windows(2)

    app3 = processes.enter_context(running([desktop_bin, "--state-dir", state], env, root, log, children=True))
    wait_for("two restored Desktop windows", lambda: len(ui.windows(app3.pid)) == 2, app3)
    wins3 = ui.windows(app3.pid)
    probe0 = root / "probe-w0"
    for _ in range(5):
        ui.submit(wins3[0], mark("probe-w0", "$PID"), clear=True)
        time.sleep(0.5)
        if probe0.is_file() and probe0.read_text().strip().isdigit():
            break
    if probe0.is_file() and probe0.read_text().strip() == str(pid1):
        window3, other3 = wins3[0], wins3[1]
    else:
        window3, other3 = wins3[1], wins3[0]
    ui.syscommand(other3, 0xF060)  # SC_CLOSE
    wait_for("one Desktop window after closing second restored window",
             lambda: len(ui.windows(app3.pid)) == 1, app3)
    expect_pid("relaunch-2-pid", pid1, app=app3, win=window3)
    expect("relaunch-2", mark("relaunch-2"), "preserved", app=app3, win=window3, probe=True)

    ui.keys(window3, "alt-f4")
    assert app3.wait(timeout=30) == 0, "Windows Desktop failed closing its last window with Alt+F4"
