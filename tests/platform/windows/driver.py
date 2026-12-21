"""Win32 window discovery, foreground keyboard input, and clipboard."""
from ctypes import POINTER, Structure, Union, WinDLL, WINFUNCTYPE, WinError, byref, create_unicode_buffer, c_wchar_p, memmove, sizeof, wstring_at
from ctypes import c_size_t, c_ssize_t
from ctypes import wintypes as W
from pathlib import Path
import subprocess
import time

user = WinDLL("user32", use_last_error=True)
kernel = WinDLL("kernel32", use_last_error=True)
shell = WinDLL("shell32")
window_callback = WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)


class KeyboardInput(Structure):
    _fields_ = [("key", W.WORD), ("scan", W.WORD), ("flags", W.DWORD),
                ("time", W.DWORD), ("extra", c_size_t)]


class MouseInput(Structure):
    _fields_ = [("x", W.LONG), ("y", W.LONG), ("data", W.DWORD),
                ("flags", W.DWORD), ("time", W.DWORD), ("extra", c_size_t)]


class InputEvent(Union):
    _fields_ = [("keyboard", KeyboardInput), ("mouse", MouseInput)]


class Input(Structure):
    _fields_ = [("kind", W.DWORD), ("event", InputEvent)]


class RECT(Structure):
    _fields_ = [("left", W.LONG), ("top", W.LONG), ("right", W.LONG), ("bottom", W.LONG)]


user.EnumWindows.argtypes = [window_callback, W.LPARAM]
user.GetWindowThreadProcessId.argtypes = [W.HWND, W.LPDWORD]
user.GetWindowTextW.argtypes = [W.HWND, W.LPWSTR, W.INT]
user.GetWindowRect.argtypes = [W.HWND, POINTER(RECT)]
user.MoveWindow.argtypes = [W.HWND, W.INT, W.INT, W.INT, W.INT, W.BOOL]
user.MoveWindow.restype = W.BOOL
user.SetCursorPos.argtypes = [W.INT, W.INT]
user.PostMessageW.argtypes = [W.HWND, W.UINT, W.WPARAM, W.LPARAM]
user.PostMessageW.restype = W.BOOL
user.SendMessageW.argtypes = [W.HWND, W.UINT, W.WPARAM, W.LPARAM]
user.SendMessageW.restype = c_ssize_t
user.IsWindowVisible.argtypes = [W.HWND]
user.IsIconic.argtypes = [W.HWND]
user.IsIconic.restype = W.BOOL
user.IsZoomed.argtypes = [W.HWND]
user.IsZoomed.restype = W.BOOL
user.ShowWindow.argtypes = [W.HWND, W.INT]
user.ShowWindow.restype = W.BOOL
user.GetClientRect.argtypes = [W.HWND, POINTER(RECT)]
user.GetClientRect.restype = W.BOOL
user.GetDpiForWindow.argtypes = [W.HWND]
user.GetDpiForWindow.restype = W.UINT
user.SetForegroundWindow.argtypes = [W.HWND]
user.BringWindowToTop.argtypes = [W.HWND]
user.BringWindowToTop.restype = W.BOOL
user.GetForegroundWindow.restype = W.HWND
user.AttachThreadInput.argtypes = [W.DWORD, W.DWORD, W.BOOL]
user.OpenInputDesktop.argtypes = [W.DWORD, W.BOOL, W.DWORD]
user.OpenInputDesktop.restype = W.HANDLE
user.CloseDesktop.argtypes = [W.HANDLE]
kernel.GetCurrentThreadId.restype = W.DWORD
user.SendInput.argtypes = [W.UINT, POINTER(Input), W.INT]
user.SendInput.restype = W.UINT
user.CreateWindowExW.argtypes = [W.DWORD, W.LPCWSTR, W.LPCWSTR, W.DWORD, W.INT, W.INT,
                                 W.INT, W.INT, W.HWND, W.HMENU, W.HINSTANCE, W.LPVOID]
user.CreateWindowExW.restype = W.HWND
user.DestroyWindow.argtypes = [W.HWND]
user.OpenClipboard.argtypes = [W.HWND]
user.SetClipboardData.argtypes = [W.UINT, W.HANDLE]
user.SetClipboardData.restype = W.HANDLE
user.GetClipboardData.argtypes = [W.UINT]
user.GetClipboardData.restype = W.HANDLE
kernel.GlobalAlloc.argtypes = [W.UINT, c_size_t]
kernel.GlobalAlloc.restype = W.HANDLE
kernel.GlobalLock.argtypes = [W.HANDLE]
kernel.GlobalLock.restype = W.LPVOID
kernel.GlobalUnlock.argtypes = [W.HANDLE]
kernel.GlobalSize.argtypes = [W.HANDLE]
kernel.GlobalSize.restype = c_size_t
kernel.GlobalFree.argtypes = [W.HANDLE]
kernel.GlobalFree.restype = W.HANDLE
kernel.OpenProcess.argtypes = [W.DWORD, W.BOOL, W.DWORD]
kernel.OpenProcess.restype = W.HANDLE
kernel.WaitForSingleObject.argtypes = [W.HANDLE, W.DWORD]
kernel.WaitForSingleObject.restype = W.DWORD
kernel.CloseHandle.argtypes = [W.HANDLE]
kernel.CloseHandle.restype = W.BOOL
shell.SHGetFolderPathW.argtypes = [W.HWND, W.INT, W.HANDLE, W.DWORD, W.LPWSTR]
shell.SHGetFolderPathW.restype = W.LONG

CONTROL = 0x11
SHIFT = 0x10
ALT = 0x12
KEYS = {
    "leader": (CONTROL, 0xDD),
    "t": (ord("T"),),
    "n": (ord("N"),),
    "h": (ord("H"),),
    "p": (ord("P"),),
    "r": (ord("R"),),
    "d": (ord("D"),),
    "x": (ord("X"),),
    "j": (ord("J"),),
    "k": (ord("K"),),
    "l": (ord("L"),),
    "lbracket": (0xDB,),
    "rbracket": (0xDD,),
    "home": (0x24,),
    "delete": (0x2E,),
    "tab": (0x09,),
    "shift-tab": (SHIFT, 0x09),
    "question": (SHIFT, 0xBF),
    "paste_input": (CONTROL, ord("V")),
    "paste": (CONTROL, SHIFT, ord("V")),
    "copy": (CONTROL, SHIFT, ord("C")),
    "alt-f4": (ALT, 0x73),
    "return": (0x0D,),
    "clear": (0x1B,),
    "escape": (0x1B,),
    "bang": (SHIFT, ord("1")),
    "shift-return": (SHIFT, 0x0D),
    "ctrl-home": (CONTROL, 0x24),
    "shift-delete": (SHIFT, 0x2E),
    "ctrl-shift-x": (CONTROL, SHIFT, ord("X")),
    "ctrl-v": (CONTROL, ord("V")),
    **{str(d): (ord(str(d)),) for d in range(10)},
}


def send(chord):
    events = [Input(1, InputEvent(keyboard=KeyboardInput(key))) for key in chord]
    events.extend(Input(1, InputEvent(keyboard=KeyboardInput(key, 0, 2)))
                  for key in reversed(chord))
    if user.SendInput(len(events), (Input * len(events))(*events), sizeof(Input)) != len(events):
        raise WinError()


def focus(window):
    if user.GetForegroundWindow() == window:
        return
    desktop = user.OpenInputDesktop(0, False, 1)  # DESKTOP_READOBJECTS
    if not desktop:
        raise RuntimeError(f"Fixture cannot access the Windows input desktop: {WinError()}")
    user.CloseDesktop(desktop)
    user.SetForegroundWindow(window)
    foreground = user.GetForegroundWindow()
    if foreground != window:
        current = kernel.GetCurrentThreadId()
        active = user.GetWindowThreadProcessId(foreground, None) if foreground else 0
        target = user.GetWindowThreadProcessId(window, None)
        attached = []
        for thread in (active, target):
            if thread and thread != current and thread not in attached:
                if user.AttachThreadInput(current, thread, True):
                    attached.append(thread)
        try:
            user.ShowWindow(window, 9 if user.IsIconic(window) else 5)
            user.BringWindowToTop(window)
            user.SetForegroundWindow(window)
            if user.GetForegroundWindow() != window:
                alt_up = (Input * 1)(Input(1, InputEvent(keyboard=KeyboardInput(ALT, 0, 2))))
                user.SendInput(1, alt_up, sizeof(Input))
                user.BringWindowToTop(window)
                user.SetForegroundWindow(window)
        finally:
            for thread in reversed(attached):
                user.AttachThreadInput(current, thread, False)
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline and user.GetForegroundWindow() != window:
        time.sleep(0.05)
    if user.GetForegroundWindow() != window:
        raise RuntimeError(f"Cannot activate fixture window {window}; foreground window is {foreground}")
    time.sleep(0.05)


def clipboard(text):
    # The clipboard API needs a window owned by the process taking ownership.
    hwnd_message = W.HWND(-3)
    owner = user.CreateWindowExW(0, "STATIC", None, 0, 0, 0, 0, 0,
                                 hwnd_message, None, None, None)
    if not owner:
        raise WinError()
    try:
        deadline = time.monotonic() + 3
        while not user.OpenClipboard(owner):
            if time.monotonic() >= deadline:
                raise WinError()
            time.sleep(0.05)
        try:
            clipboard_text(text)
        finally:
            user.CloseClipboard()
    finally:
        user.DestroyWindow(owner)


def wait_pid_dead(pid, timeout=10):
    synchronize = 0x00100000
    handle = kernel.OpenProcess(synchronize, False, int(pid))
    if not handle:
        return
    try:
        result = kernel.WaitForSingleObject(handle, int(timeout * 1000))
        if result != 0:
            raise AssertionError(f"Process {pid} did not exit within {timeout}s (wait={result})")
    finally:
        kernel.CloseHandle(handle)


def clipboard_text(text):
    gmem_moveable = 2
    cf_unicode_text = 13
    data = text.encode("utf-16-le") + b"\0\0"
    handle = kernel.GlobalAlloc(gmem_moveable, len(data))
    if not handle:
        raise WinError()
    try:
        address = kernel.GlobalLock(handle)
        if not address:
            raise WinError()
        try:
            memmove(address, data, len(data))
        finally:
            kernel.GlobalUnlock(handle)
        if not user.EmptyClipboard() or not user.SetClipboardData(cf_unicode_text, handle):
            raise WinError()
        handle = None  # The window manager now owns the clipboard allocation.
    finally:
        if handle:
            kernel.GlobalFree(handle)


class Desktop:
    def window(self, pid):
        return next(iter(self.windows(pid)), None)

    def windows(self, pid):
        windows = []

        @window_callback
        def find(handle, _):
            owner = W.DWORD()
            user.GetWindowThreadProcessId(handle, byref(owner))
            if owner.value == pid and user.IsWindowVisible(handle):
                windows.append(handle)
            return True

        if not user.EnumWindows(find, 0):
            raise WinError()
        return windows

    def window_titles(self, pid):
        titles = []
        for handle in self.windows(pid):
            buffer = create_unicode_buffer(256)
            user.GetWindowTextW(handle, buffer, len(buffer))
            if buffer.value:
                titles.append(buffer.value)
        return titles

    def window_size(self, window):
        rect = RECT()
        if not user.GetWindowRect(window, byref(rect)):
            raise WinError()
        return rect.right - rect.left, rect.bottom - rect.top

    def window_rect(self, window):
        rect = RECT()
        if not user.GetWindowRect(window, byref(rect)):
            raise WinError()
        return rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top

    def set_window_rect(self, window, x, y, width, height):
        if not user.MoveWindow(window, int(x), int(y), int(width), int(height), True):
            raise WinError()

    def window_pid(self, window):
        owner = W.DWORD()
        user.GetWindowThreadProcessId(window, byref(owner))
        return owner.value

    def foreground_window(self):
        return user.GetForegroundWindow()

    def foreground_pid(self):
        hwnd = user.GetForegroundWindow()
        if not hwnd:
            return 0, None
        return self.window_pid(hwnd), hwnd

    def minimize(self, window):
        user.ShowWindow(window, 6)  # SW_MINIMIZE

    def restore(self, window):
        user.ShowWindow(window, 9)  # SW_RESTORE

    def is_iconic(self, window):
        return bool(user.IsIconic(window))

    def is_zoomed(self, window):
        return bool(user.IsZoomed(window))

    def syscommand(self, window, command):
        if not user.PostMessageW(window, 0x0112, command, 0):
            raise WinError()

    def hit_test(self, window, x, y):
        rect = RECT()
        if not user.GetWindowRect(window, byref(rect)):
            raise WinError()
        sx = rect.left + int(x)
        sy = rect.top + int(y)
        lparam = ((sy & 0xFFFF) << 16) | (sx & 0xFFFF)
        return user.SendMessageW(window, 0x0084, 0, lparam)

    def clear_clipboard(self):
        clipboard("")

    def dpi_scale(self, window):
        dpi = user.GetDpiForWindow(window)
        return (dpi if dpi else 96) / 96.0

    def client_size(self, window):
        rect = RECT()
        if not user.GetClientRect(window, byref(rect)):
            raise WinError()
        return rect.right - rect.left, rect.bottom - rect.top

    def client_click(self, window, x, y):
        focus(window)
        scale = self.dpi_scale(window)
        px = round(x * scale)
        py = round(y * scale)
        lparam = ((py & 0xFFFF) << 16) | (px & 0xFFFF)
        for message, wparam in ((0x0200, 0), (0x0201, 1), (0x0202, 0)):
            if not user.PostMessageW(window, message, wparam, lparam):
                raise WinError()

    def keys_focused(self, window, *names):
        for name in names:
            if user.GetForegroundWindow() != window:
                raise RuntimeError("Fixture window lost keyboard focus")
            send(KEYS[name])
            time.sleep(0.05)

    def click(self, window, x, y):
        focus(window)
        lparam = ((int(y) & 0xFFFF) << 16) | (int(x) & 0xFFFF)
        for message, wparam in ((0x0200, 0), (0x0201, 1), (0x0202, 0)):
            if not user.PostMessageW(window, message, wparam, lparam):
                raise WinError()

    def drag(self, window, x1, y1, x2, y2, *, steps=10):
        focus(window)
        scale = self.dpi_scale(window)
        sx1, sy1 = round(x1 * scale), round(y1 * scale)
        sx2, sy2 = round(x2 * scale), round(y2 * scale)
        start = ((sy1 & 0xFFFF) << 16) | (sx1 & 0xFFFF)
        end = ((sy2 & 0xFFFF) << 16) | (sx2 & 0xFFFF)
        if not user.PostMessageW(window, 0x0200, 0, start):
            raise WinError()
        if not user.PostMessageW(window, 0x0201, 1, start):
            raise WinError()
        time.sleep(0.03)
        for step in range(1, steps + 1):
            px = round(sx1 + (sx2 - sx1) * step / steps)
            py = round(sy1 + (sy2 - sy1) * step / steps)
            pos = ((py & 0xFFFF) << 16) | (px & 0xFFFF)
            if not user.PostMessageW(window, 0x0200, 1, pos):
                raise WinError()
            time.sleep(0.015)
        if not user.PostMessageW(window, 0x0202, 0, end):
            raise WinError()
        time.sleep(0.05)

    def close_window(self, window):
        if not user.PostMessageW(window, 0x0010, 0, 0):
            raise WinError()

    def scroll(self, window, x, y, delta_clicks, count=1):
        focus(window)
        rect = RECT()
        if not user.GetWindowRect(window, byref(rect)):
            raise WinError()
        sx = rect.left + int(x)
        sy = rect.top + int(y)
        wparam = ((int(delta_clicks) * 120) & 0xFFFF) << 16
        lparam = ((sy & 0xFFFF) << 16) | (sx & 0xFFFF)
        for _ in range(count):
            if not user.PostMessageW(window, 0x020A, wparam, lparam):
                raise WinError()
            time.sleep(0.03)

    def deck_window(self):
        windows = []

        @window_callback
        def find(handle, _):
            if user.IsWindowVisible(handle):
                buffer = create_unicode_buffer(256)
                user.GetWindowTextW(handle, buffer, len(buffer))
                if buffer.value == "Corvid Agent Deck":
                    windows.append(handle)
            return True

        if not user.EnumWindows(find, 0):
            raise WinError()
        return next(iter(windows), None)

    def keys(self, window, *names):
        focus(window)
        for name in names:
            if user.GetForegroundWindow() != window:
                raise RuntimeError("Fixture window lost keyboard focus")
            send(KEYS[name])
            time.sleep(0.1)

    def submit(self, window, text, *, clear=False):
        clipboard(text)
        keys = ("clear", "paste", "return") if clear else ("paste", "return")
        self.keys(window, *keys)

    def paste_text(self, window, text):
        clipboard(text)
        self.keys(window, "paste_input")

    def clipboard_text(self):
        cf_unicode_text = 13
        deadline = time.monotonic() + 3
        while not user.OpenClipboard(None):
            if time.monotonic() >= deadline:
                raise WinError()
            time.sleep(0.05)
        try:
            handle = user.GetClipboardData(cf_unicode_text)
            if not handle:
                return ""
            address = kernel.GlobalLock(handle)
            if not address:
                return ""
            try:
                return wstring_at(address)
            finally:
                kernel.GlobalUnlock(handle)
        finally:
            user.CloseClipboard()

    def run_command(self, window, query):
        clipboard(query)
        self.keys(window, "leader", "question", "paste_input", "return")

    def agent_deck_shortcuts(self):
        csidl_programs = 2
        buffer = create_unicode_buffer(260)
        if shell.SHGetFolderPathW(None, csidl_programs, None, 0, buffer) != 0:
            raise RuntimeError("Could not locate the Windows Start Menu Programs folder")
        programs = Path(buffer.value)
        return tuple(sorted(programs.glob("Corvid Agent Deck*.lnk")))

    def screenshot(self, window, destination):
        subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy",
                        "Bypass", "-File", Path(__file__).with_name("capture.ps1"),
                        str(window), destination], timeout=15, check=True)
