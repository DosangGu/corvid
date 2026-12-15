"""Verify that an Agent Deck card click transfers macOS keyboard focus."""
import subprocess
import time

from deck_focus_fixture import launch_agent
from macos.test_desktop_paste import wait_for_route
from scenario import wait_for


def fields(line):
    return dict(field.split("=", 1) for field in line.split() if "=" in field)


def terminals_by_id(cli, env):
    terminals = subprocess.check_output([cli, "control", "terminals"], env=env, text=True, timeout=5)
    return {
        line.split()[0]: fields(line)
        for line in terminals.splitlines()
        if line and "phase=None" not in line
    }


def available_agents(cli, env):
    by_term = terminals_by_id(cli, env)
    return list(by_term.values()) if len(by_term) == 2 else None


def launch_agents(cli, env, root, daemon):
    names = {}

    def new_terminal():
        terminals = set(terminals_by_id(cli, env))
        new = terminals - names.keys()
        if len(new) == 1:
            return new.pop()

    for name in ("second", "first"):
        launch_agent(cli, env, root, name)
        terminal = wait_for(f"{name} fixture terminal", new_terminal, daemon)
        names[terminal] = name
        if name == "second":
            time.sleep(0.05)
    return names


def occupied_cards(cli, env, reader):
    slots = subprocess.check_output([*reader, "slots"], env=env, text=True, timeout=5)
    cards = [fields(line) for line in slots.splitlines()
             if line.startswith("slot=") and "availability=Available" in line.split()]
    if len(cards) != 2:
        return None

    by_term = terminals_by_id(cli, env)
    ids = [card["run"].rsplit("/", 1)[-1] for card in cards]
    if all(tid in by_term for tid in ids):
        return [by_term[tid] for tid in ids]


def open_deck(ui, desktop, deck_pid, expanded):
    deck = ui.window(deck_pid)
    if not deck:
        ui.click_status(deck_pid)
        deck = wait_for("the Deck menu bar panel", lambda: ui.window(deck_pid), desktop)
    width, _ = ui.window_size(deck)
    if (width > 600) != expanded:
        # The 30pt expand control sits to the left of the 30pt close control.
        ui.click(deck, width - 57, 18)
        wait_for("the requested Deck layout", lambda: (ui.window_size(deck)[0] > 600) == expanded,
                 desktop)
    return deck


def activate_finder(ui, desktop):
    subprocess.run(["open", "-b", "com.apple.finder"], check=True, timeout=10)
    wait_for("Finder to enter the foreground",
             lambda: ui.frontmost()[1] == "com.apple.finder", desktop)


def verify_focus(ui, desktop, window, deck_pid, root, *, cli, env, names,
                 other=None):
    layouts = ((False, False), (True, False), (True, True), (False, True))
    numbered_layouts = enumerate(layouts) if other is None else [(len(layouts), layouts[0])]
    for scenario, (expanded, minimized) in numbered_layouts:
        wait_for("two running agents",
                 lambda: available_agents(cli, env), desktop)
        by_name = {name: terminal for terminal, name in names.items()}
        ordered = [by_name["first"], by_name["second"]]
        initial = wait_for_route(cli, env, desktop, "initial Desktop writer", lambda route: True)
        index = 1 if initial[1] == ordered[0] else 0
        terminal = ordered[index]
        name = names[terminal]
        layout = "expanded" if expanded else "compact"
        state = "minimized" if minimized else "behind Finder"
        description = f"{layout} Deck, Desktop {state}, agent {name}"
        if other is not None:
            description += ", second Desktop running"
        print(f"CHECK {description}", flush=True)
        if minimized and ui.window(desktop.pid):
            ui.minimize(window)
            wait_for("Desktop to minimize", lambda: ui.window(desktop.pid) is None, desktop)

        # Switch away from Desktop as setup. The test driver never switches
        # back to Desktop after a slot click.
        activate_finder(ui, desktop)
        deck = open_deck(ui, desktop, deck_pid, expanded)
        assert ui.frontmost()[0] != window[0], "Opening the Deck activated Desktop before the click"
        # Toggling the layout is itself a click on the Deck panel.
        if ui.frontmost()[1] != "com.apple.finder":
            activate_finder(ui, desktop)

        # Center of an occupied card in the first row of the default 4x2 Deck.
        x, y = (108 + 194 * index, 297) if expanded else (55 + 94 * index, 84)
        ui.click(deck, x, y)
        wait_for_route(cli, env, desktop, f"slot click to select {name}'s pane",
                       lambda route: route[1] == terminal)

        def target_is_frontmost():
            pid, _ = ui.frontmost()
            if other is not None:
                assert pid != str(other.pid), "The competing Desktop received foreground focus"
            return pid == window[0] and ui.window(desktop.pid) == window

        try:
            wait_for(f"the Desktop window to enter the foreground for {name}",
                     target_is_frontmost, desktop, timeout=6)
        except AssertionError as error:
            raise AssertionError(
                f"{error}; selected {name}'s pane; foreground app was {ui.frontmost()}"
            ) from error

        token = f"414{scenario}"
        ui.keys_focused(window, "clear", *token, "return")
        marker = root / f"input-{name}"
        wait_for(f"keyboard input in {name}'s pane",
                 lambda: marker.exists() and marker.read_text() == token, desktop)
