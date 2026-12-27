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
JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS = 1
JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS = 9
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
TH32CS_SNAPPROCESS = 0x00000002
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
INVALID_HANDLE_VALUE = -1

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


def _windows_kernel32():
    import ctypes
    from ctypes import wintypes as W

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateJobObjectW.argtypes = [ctypes.c_void_p, W.LPCWSTR]
    kernel.CreateJobObjectW.restype = W.HANDLE
    kernel.SetInformationJobObject.argtypes = [W.HANDLE, ctypes.c_int, ctypes.c_void_p, W.DWORD]
    kernel.SetInformationJobObject.restype = W.BOOL
    kernel.QueryInformationJobObject.argtypes = [
        W.HANDLE, ctypes.c_int, ctypes.c_void_p, W.DWORD, ctypes.POINTER(W.DWORD),
    ]
    kernel.QueryInformationJobObject.restype = W.BOOL
    kernel.AssignProcessToJobObject.argtypes = [W.HANDLE, W.HANDLE]
    kernel.AssignProcessToJobObject.restype = W.BOOL
    kernel.TerminateJobObject.argtypes = [W.HANDLE, W.UINT]
    kernel.TerminateJobObject.restype = W.BOOL
    kernel.CloseHandle.argtypes = [W.HANDLE]
    kernel.CloseHandle.restype = W.BOOL
    kernel.CreateToolhelp32Snapshot.argtypes = [W.DWORD, W.DWORD]
    kernel.CreateToolhelp32Snapshot.restype = W.HANDLE
    kernel.Process32FirstW.argtypes = [W.HANDLE, ctypes.c_void_p]
    kernel.Process32FirstW.restype = W.BOOL
    kernel.Process32NextW.argtypes = [W.HANDLE, ctypes.c_void_p]
    kernel.Process32NextW.restype = W.BOOL
    kernel.OpenProcess.argtypes = [W.DWORD, W.BOOL, W.DWORD]
    kernel.OpenProcess.restype = W.HANDLE
    kernel.QueryFullProcessImageNameW.argtypes = [W.HANDLE, W.DWORD, W.LPWSTR, ctypes.POINTER(W.DWORD)]
    kernel.QueryFullProcessImageNameW.restype = W.BOOL
    return kernel


def _windows_job_structs():
    import ctypes
    from ctypes import wintypes as W

    class JobObjectBasicAccountingInformation(ctypes.Structure):
        _fields_ = [
            ("TotalUserTime", ctypes.c_int64),
            ("TotalKernelTime", ctypes.c_int64),
            ("ThisPeriodTotalUserTime", ctypes.c_int64),
            ("ThisPeriodTotalKernelTime", ctypes.c_int64),
            ("TotalPageFaultCount", W.DWORD),
            ("TotalProcesses", W.DWORD),
            ("ActiveProcesses", W.DWORD),
            ("TotalTerminatedProcesses", W.DWORD),
        ]

    class JobObjectBasicLimitInformation(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", W.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", W.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", W.DWORD),
            ("SchedulingClass", W.DWORD),
        ]

    class IoCounters(ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", ctypes.c_uint64),
            ("WriteOperationCount", ctypes.c_uint64),
            ("OtherOperationCount", ctypes.c_uint64),
            ("ReadTransferCount", ctypes.c_uint64),
            ("WriteTransferCount", ctypes.c_uint64),
            ("OtherTransferCount", ctypes.c_uint64),
        ]

    class JobObjectExtendedLimitInformation(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", JobObjectBasicLimitInformation),
            ("IoInfo", IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    return JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation


class WindowsProcessJob:
    """Windows Job Object that tracks and tears down an entire fixture process tree."""

    def __init__(self):
        import ctypes
        from ctypes import wintypes as W

        self._ctypes = ctypes
        self._wintypes = W
        self._kernel = _windows_kernel32()
        self._accounting_cls, extended_cls = _windows_job_structs()
        handle = self._kernel.CreateJobObjectW(None, None)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        self.handle = handle
        info = extended_cls()
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        ok = self._kernel.SetInformationJobObject(
            self.handle,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            ctypes.byref(info),
            ctypes.sizeof(info),
        )
        if not ok:
            error = ctypes.WinError(ctypes.get_last_error())
            self.close()
            raise error

    def assign(self, process):
        if not self.handle:
            return False
        raw_handle = getattr(process, "_handle", None)
        if raw_handle is None:
            return False
        try:
            return bool(self._kernel.AssignProcessToJobObject(self.handle, int(raw_handle)))
        except (OSError, TypeError, ValueError):
            return False

    def active_processes(self):
        if not self.handle:
            return None
        info = self._accounting_cls()
        returned = self._wintypes.DWORD(0)
        ok = self._kernel.QueryInformationJobObject(
            self.handle,
            JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS,
            self._ctypes.byref(info),
            self._ctypes.sizeof(info),
            self._ctypes.byref(returned),
        )
        if not ok:
            return None
        return int(info.ActiveProcesses)

    def wait_until_empty(self, *, timeout=5.0, interval=0.05):
        deadline = time.monotonic() + timeout
        while True:
            active = self.active_processes()
            if active == 0:
                return True
            if active is None or time.monotonic() >= deadline:
                return False
            time.sleep(interval)

    def terminate_and_wait(self, *, timeout=10.0):
        if not self.handle:
            return False
        self._kernel.TerminateJobObject(self.handle, 1)
        return self.wait_until_empty(timeout=timeout)

    def close(self):
        if self.handle:
            handle = self.handle
            self.handle = None
            self._kernel.CloseHandle(handle)


def create_windows_process_job():
    if os.name != "nt":
        return None
    try:
        return WindowsProcessJob()
    except OSError:
        return None


def _describe_locking_processes(root_path):
    if os.name != "nt":
        return []
    import ctypes
    from ctypes import wintypes as W

    class ProcessEntry32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", W.DWORD),
            ("cntUsage", W.DWORD),
            ("th32ProcessID", W.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", W.DWORD),
            ("cntThreads", W.DWORD),
            ("th32ParentProcessID", W.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", W.DWORD),
            ("szExeFile", W.WCHAR * 260),
        ]

    kernel = _windows_kernel32()
    invalid = ctypes.c_void_p(INVALID_HANDLE_VALUE).value
    snapshot = kernel.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if not snapshot or snapshot == invalid:
        return []

    target_prefix = os.path.normcase(os.path.realpath(str(root_path))).rstrip("\\/") + "\\"
    matches = []
    entry = ProcessEntry32W()
    entry.dwSize = ctypes.sizeof(entry)
    try:
        ok = kernel.Process32FirstW(snapshot, ctypes.byref(entry))
        while ok:
            pid = int(entry.th32ProcessID)
            ppid = int(entry.th32ParentProcessID)
            handle = kernel.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
            if handle:
                try:
                    size = W.DWORD(32768)
                    buf = ctypes.create_unicode_buffer(size.value)
                    if kernel.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
                        image = os.path.normcase(os.path.realpath(buf.value))
                        if image.startswith(target_prefix):
                            matches.append((pid, ppid, buf.value))
                finally:
                    kernel.CloseHandle(handle)
            ok = kernel.Process32NextW(snapshot, ctypes.byref(entry))
    finally:
        kernel.CloseHandle(snapshot)
    return matches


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


def stop_process_tree(process, *, timeout=15.0, drain=False, job=None):
    if process.poll() is None:
        if os.name == "nt":
            stopped = False
            if job is not None:
                stopped = job.terminate_and_wait(timeout=min(timeout, 10.0))
            if not stopped:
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
            if job is None or not job.terminate_and_wait(timeout=min(timeout, 10.0)):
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
                ):
                    raise
                if time.monotonic() >= deadline:
                    try:
                        owners = _describe_locking_processes(directory.name)
                    except (AttributeError, ImportError, OSError):
                        owners = []
                    if owners:
                        details = ", ".join(
                            f"pid={pid} ppid={ppid} image={image}"
                            for pid, ppid, image in owners
                        )
                        print(
                            f"cleanup diagnostic: surviving processes under {directory.name}: {details}",
                            file=sys.stderr,
                            flush=True,
                        )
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
