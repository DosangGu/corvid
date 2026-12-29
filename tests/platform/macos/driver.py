"""Quartz window discovery and native Cocoa input."""
from contextlib import contextmanager
from pathlib import Path
import shutil
import subprocess
import sys
import time

_DEPLOY = str(Path(__file__).resolve().parents[3] / "deploy")
if _DEPLOY not in sys.path:
    sys.path.insert(0, _DEPLOY)

from macos_package import plist, sign


def bundle_desktop(cli, desktop, deck, root):
    app = root / "Corvid.app"
    contents = app / "Contents"
    binaries = contents / "MacOS"
    binaries.mkdir(parents=True)
    for source in (cli, desktop, cli.with_name("corvidd")):
        shutil.copy2(source, binaries / source.name)
    plist(app, "Corvid", desktop.name, "org.corvid.desktop.ui-test", "0.0.0")
    resources = contents / "Resources/plugins"
    repo_plugins = Path(__file__).resolve().parents[3] / "plugins"
    helper_binary = None
    if deck is not None and Path(deck).is_file():
        helper = contents / "Helpers/Corvid Agent Deck.app"
        helper_binary = helper / "Contents/MacOS/corvid-agent-deck"
        helper_binary.parent.mkdir(parents=True)
        shutil.copy2(deck, helper_binary)
        plist(helper, "Corvid Agent Deck", helper_binary.name,
              "org.corvid.agent-deck.ui-test", "0.0.0", background=True)
        deck_dir = resources / "agent-deck"
        deck_dir.mkdir(parents=True)
        shutil.copy2(repo_plugins / "agent-deck/plugin.json", deck_dir / "plugin.json")
        sign(helper)
    ai_agents = cli.with_name("corvid-ai-agents")
    if ai_agents.exists():
        ai_dir = resources / "ai-agents"
        ai_dir.mkdir(parents=True)
        shutil.copy2(ai_agents, ai_dir / "corvid-ai-agents")
        shutil.copy2(repo_plugins / "ai-agents/plugin.json", ai_dir / "plugin.json")
        sign(ai_dir / "corvid-ai-agents")
    for binary in ("corvid", "corvidd"):
        sign(binaries / binary)
    sign(app)
    return binaries / cli.name, binaries / desktop.name, helper_binary


class Desktop:
    def __init__(self, root):
        self.helper = root / "macos-ui"
        subprocess.run(["swiftc", Path(__file__).with_suffix(".swift"), "-o", self.helper],
                       check=True, timeout=90)

    def window(self, pid):
        window = subprocess.check_output([self.helper, "window", str(pid)], timeout=5).strip()
        if window:
            return str(pid), window.decode("ascii")

    def windows(self, pid):
        output = subprocess.check_output([self.helper, "windows", str(pid)], text=True, timeout=5)
        return [(str(pid), num) for num in output.splitlines() if num]

    def window_titles(self, pid):
        output = subprocess.check_output([self.helper, "window-titles", str(pid)], text=True, timeout=5)
        return [line for line in output.splitlines() if line]

    def deck_window(self, executable=None):
        cmd = [self.helper, "deck-window"]
        if executable is not None:
            cmd.append(str(Path(executable).resolve()))
        output = subprocess.check_output(cmd, text=True, timeout=5).strip()
        if output:
            pid, _, number = output.partition(" ")
            return pid, number

    def dump_windows(self):
        return subprocess.check_output([self.helper, "dump-windows"], text=True, timeout=5).strip()

    def click_status(self, pid):
        subprocess.run([self.helper, "click-status", str(pid)], check=True, timeout=5)

    def frontmost(self):
        app = subprocess.check_output([self.helper, "frontmost"], text=True, timeout=5).strip()
        pid, _, bundle_id = app.partition(" ")
        return pid, bundle_id

    def click(self, window, x, y):
        subprocess.run([self.helper, "click", *window, str(x), str(y)], check=True, timeout=5)

    def drag(self, window, x1, y1, x2, y2):
        subprocess.run([self.helper, "drag", *window, str(x1), str(y1), str(x2), str(y2)],
                       check=True, timeout=10)

    def reopen(self, pid):
        subprocess.run([self.helper, "reopen", str(pid)], check=True, timeout=5)

    def ax_button(self, pid, label):
        output = subprocess.check_output([self.helper, "ax-button", str(pid), label],
                                         text=True, timeout=5).strip()
        if output:
            return tuple(map(int, output.split()))

    def scroll(self, window, x, y, delta_y, count=1):
        subprocess.run([self.helper, "scroll", *window, str(x), str(y), str(delta_y), str(count)],
                       check=True, timeout=10)

    def window_size(self, window):
        dimensions = subprocess.check_output([self.helper, "size", *window], text=True, timeout=5)
        return tuple(map(int, dimensions.split()))

    def minimize(self, window):
        subprocess.run([self.helper, "minimize", window[0]], check=True, timeout=5)

    def submit(self, window, text, *, clear=False):
        keys = ("clear", "paste", "return") if clear else ("paste", "return")
        subprocess.run([self.helper, "submit", window[0], *keys], input=text.encode("utf-8"),
                       check=True, timeout=10)

    def paste_text(self, window, text):
        subprocess.run([self.helper, "submit", window[0], "paste"], input=text.encode("utf-8"),
                       check=True, timeout=10)

    def clipboard(self):
        return subprocess.check_output(["pbpaste"], timeout=5)

    def run_command(self, window, query):
        subprocess.run([self.helper, "submit", window[0], "leader", "question", "paste", "return"],
                       input=query.encode("utf-8"), check=True, timeout=10)

    def keys_focused(self, window, *keys):
        subprocess.run([self.helper, "keys-focused", window[0], *keys], check=True, timeout=10)

    def keys(self, window, *keys):
        subprocess.run([self.helper, "keys", window[0], *keys], check=True, timeout=10)

    def current_input_source(self):
        output = subprocess.check_output([self.helper, "current-input-source"],
                                         text=True, timeout=5).strip()
        return output or None

    def select_input_source(self, source_id):
        result = subprocess.run([self.helper, "select-input-source", source_id],
                                capture_output=True, text=True, timeout=5)
        if result.returncode == 0:
            time.sleep(0.15)
            return True
        if result.returncode == 2:
            return False
        raise RuntimeError(result.stderr.strip() or f"Failed to select input source {source_id}")

    def select_ascii_input_source(self):
        result = subprocess.run([self.helper, "select-ascii-input-source"],
                                capture_output=True, text=True, timeout=5)
        if result.returncode == 0:
            time.sleep(0.15)
            return result.stdout.strip() or None
        if result.returncode == 2:
            return None
        raise RuntimeError(result.stderr.strip() or "Failed to select an ASCII input source")

    @contextmanager
    def ascii_input_source(self):
        original = self.current_input_source()
        selected = self.select_ascii_input_source()
        try:
            yield selected
        finally:
            if original and original != selected:
                self.select_input_source(original)

    @contextmanager
    def temporary_input_source(self, source_id):
        original = self.current_input_source()
        switched = self.select_input_source(source_id)
        try:
            yield switched
        finally:
            if switched and original and original != source_id:
                self.select_input_source(original)

    def screenshot(self, window, destination):
        subprocess.run(["screencapture", "-x", "-l", window[1], destination],
                       check=True, timeout=10)
