"""Start real managed terminals backed by a synthetic OSC 7501 agent."""
import os
from pathlib import Path
import subprocess
import time


def agent_environment(cli, root, env):
    fixture = Path(__file__).with_name("fixtures") / "deck_focus_agent.rs"
    binary = root / ("claude.exe" if os.name == "nt" else "claude")
    subprocess.run(["rustc", "--edition=2024", fixture, "-o", binary],
                   check=True, timeout=30)
    return dict(env, CORVID_FIXTURE_DIR=str(root),
                PATH=str(root) + os.pathsep + env["PATH"])


def launch_agent(cli, env, root, name):
    if os.name == "nt":
        _launch_agent_windows(cli, env, root, name)
    else:
        _launch_agent_unix(cli, env, root, name)


def _launch_agent_unix(cli, env, root, name):
    import errno
    import fcntl
    import pty
    import signal
    import struct
    import termios

    title = {"first": "SSH reconnect review", "second": "Release checklist"}[name]
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(root)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        os.execve(cli, [str(cli), "attach", "--new-tab", title, "--", "claude", name], env)
    os.set_blocking(master, False)
    output = bytearray()
    deadline = time.monotonic() + 15
    try:
        marker = root / f"ready-{name}"
        while time.monotonic() < deadline:
            if marker.exists():
                return
            try:
                chunk = os.read(master, 16384)
            except BlockingIOError:
                chunk = None
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                chunk = b""
            if chunk:
                output.extend(chunk)
            elif chunk == b"":
                break
            time.sleep(0.1)
        raise AssertionError(f"Agent {name} did not attach: {output[-1500:]!r}")
    finally:
        os.close(master)
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)


def _launch_agent_windows(cli, env, root, name):
    from ctypes import (
        POINTER,
        Structure,
        WinDLL,
        WinError,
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
    kernel.WaitForSingleObject.argtypes = [W.HANDLE, W.DWORD]
    kernel.WaitForSingleObject.restype = W.DWORD
    kernel.TerminateProcess.argtypes = [W.HANDLE, W.UINT]
    kernel.TerminateProcess.restype = W.BOOL
    kernel.CloseHandle.argtypes = [W.HANDLE]
    kernel.CloseHandle.restype = W.BOOL

    title = {"first": "SSH reconnect review", "second": "Release checklist"}[name]
    cmdline = subprocess.list2cmdline(
        [str(cli), "attach", "--new-tab", title, "--", "claude.exe", name]
    )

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
        proc_thread_attribute_pseudoconsole = 0x00020016
        if not kernel.UpdateProcThreadAttribute(
            attr_list, 0, proc_thread_attribute_pseudoconsole,
            hpc, sizeof(c_void_p), None, None,
        ):
            raise WinError()

        si = STARTUPINFOEXW()
        si.StartupInfo.cb = sizeof(STARTUPINFOEXW)
        si.StartupInfo.dwFlags = 0x00000100  # STARTF_USESTDHANDLES
        from ctypes import addressof
        si.lpAttributeList = addressof(attr_list)

        env_items = "".join(f"{k}={v}\0" for k, v in env.items()) + "\0"
        env_buf = create_unicode_buffer(env_items)
        cmd_buf = create_unicode_buffer(cmdline)
        extended_startupinfo_present = 0x00080000
        create_unicode_environment = 0x00000400

        if not kernel.CreateProcessW(
            None,
            cmd_buf,
            None,
            None,
            False,
            extended_startupinfo_present | create_unicode_environment,
            env_buf,
            str(root),
            byref(si),
            byref(pi),
        ):
            raise WinError()

        drain_thread = threading.Thread(target=drain_output, daemon=True)
        drain_thread.start()

        marker = root / f"ready-{name}"
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if marker.exists():
                return
            if kernel.WaitForSingleObject(pi.hProcess, 0) == 0:
                break
            time.sleep(0.1)
        raise AssertionError(f"Agent {name} did not attach: {bytes(output[-1500:])!r}")
    finally:
        if pi.hProcess:
            kernel.TerminateProcess(pi.hProcess, 1)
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
