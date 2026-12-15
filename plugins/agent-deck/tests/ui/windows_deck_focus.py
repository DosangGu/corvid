"""Verify that an Agent Deck card click transfers Windows keyboard focus."""
import time

from deck_focus_fixture import launch_agent
from scenario import wait_for


def launch_agents(cli, env, root, daemon):
    for name in ("second", "first"):
        launch_agent(cli, env, root, name)
        if name == "second":
            time.sleep(0.05)
    return ("first", "second")


def ensure_deck_layout(ui, desktop, deck, expanded):
    def logical_width():
        return ui.client_size(deck)[0] / ui.dpi_scale(deck)

    width = logical_width()
    if (width > 600) != expanded:
        # The 30pt expand control sits to the left of the 30pt close control.
        ui.client_click(deck, width - 53, 18)
        wait_for("the requested Deck layout",
                 lambda: (logical_width() > 600) == expanded, desktop)


def verify_focus(ui, desktop, window, deck, root, *, cli, env, names, other=None):
    from windows.driver import focus

    scenarios = (
        ((0, False, False, 0), (1, True, False, 1), (2, True, True, 0), (3, False, True, 1))
        if other is None
        else ((4, False, False, 0),)
    )
    for scenario, expanded, minimized, index in scenarios:
        name = names[index]
        layout = "expanded" if expanded else "compact"
        state = "minimized" if minimized else "unfocused"
        description = f"{layout} Deck, Desktop {state}, agent {name}"
        if other is not None:
            description += ", second Desktop running"
        print(f"CHECK {description}", flush=True)

        if minimized and not ui.is_iconic(window):
            ui.minimize(window)
            wait_for("Desktop to minimize", lambda: ui.is_iconic(window), desktop)

        ensure_deck_layout(ui, desktop, deck, expanded)

        # Center of an occupied card in the first row of the default 4x2 Deck.
        x, y = (108 + 194 * index, 297) if expanded else (55 + 94 * index, 84)

        def click_and_check_focus():
            focus(deck)
            assert ui.foreground_window() != window, (
                "Opening/focusing Deck left Desktop in the foreground"
            )
            ui.client_click(deck, x, y)
            deadline = time.monotonic() + 0.6
            while time.monotonic() < deadline:
                fg_pid, fg_hwnd = ui.foreground_pid()
                if other is not None:
                    assert fg_pid != other.pid, "The competing Desktop received foreground focus"
                if fg_hwnd == window and not ui.is_iconic(window):
                    return True
                time.sleep(0.05)
            return False

        try:
            wait_for(f"the Desktop window to enter the foreground for {name}",
                     click_and_check_focus, desktop, timeout=15)
        except AssertionError as error:
            raise AssertionError(
                f"{error}; agent={name}; foreground=(pid, hwnd)={ui.foreground_pid()}"
            ) from error

        # A restored window can briefly settle focus/resize before receiving typed keys.
        time.sleep(0.3)
        token = f"414{scenario}"
        ui.keys_focused(window, "clear", *token, "return")
        marker = root / f"input-{name}"
        wait_for(f"keyboard input in {name}'s pane",
                 lambda: marker.exists() and marker.read_text() == token, desktop)
