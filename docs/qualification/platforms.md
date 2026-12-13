# Platform Verification and Qualification

> Consolidated verification logs, ARM64/release validation boundaries, and remaining device qualification.
> Historical `corvid-companion` / `corvid-presentation` / WezTerm pairing checks were retired in Phase 7 ([#846](https://github.com/DosangGu/corvid/issues/846)).

## Desktop Verification

`cargo test --locked -p corvid-agent-deck-ui` checks slot prioritization, connection state,
and notification routing without a display. The Windows desktop binary
cross-linked for `x86_64-pc-windows-gnu`. Wine 11.21 ran its tests and
rendered the offline window.

The Windows pipe and storage tests verified private state ACLs and named-pipe
ownership across Windows PE (`26100.9457`) and Windows x64 (`26300.9711`) using
MSVC Rust and `protoc` 36.1.

## Deferred Platform Verification

### Installed Windows

Use the desktop board with a paired SSH TUI to verify focus, held-gesture
fencing, overflow, and restart recovery. Capture the activation outcome and
confirm that focus preserves the open terminal inventory and a pending remote
provider question. Follow the [local reboot procedure](#local-pc-reboot-reproduction)
with a separate Linux execution host to confirm that a new Windows logon
restores slots and requires a new pairing.

### macOS

Apple Silicon runtime, workspace, installer, and app/DMG CI runs on
`macos-latest`. Packages target macOS 15 or later.
See [macOS support](../guides/desktop.md#macos) for commands and default paths. Manual
qualification should record the OS build, CPU architecture, terminal emulator,
and SSH version, and exercise the terminal compatibility suite (A19). Native
permission prompts, login/reboot behavior, multiple displays, and non-Latin
IME interaction remain separate manual checks.

## ARM64 and Release Validation

## ARM64 validation

Linux and Windows ARM64 assets are produced by `ubuntu-26.04-arm` and
`windows-11-arm` runners. They run runtime and workspace tests, Clippy,
installer lifecycle checks, and native package assembly. Linux ARM64 also runs
the PTY, SSH reconnect, and Xvfb Desktop checks. Release assembly requires both
architectures and checks daemon manifests and Setup provenance.

Desktop probes the execution host's architecture before selecting a daemon for
installation or upgrade, including ARM64 WSL. Existing working connections do not
need a new architecture probe. Windows installers detect the native OS architecture
even from an emulated PowerShell process. Updates preserve the installed package's
architecture; `install.ps1 -Target` supports that choice explicitly.

This support applies to builds from this revision and future releases. It does not
add assets to already published releases. Physical ARM64 GPU rendering and interactive Windows ConPTY behavior still
need device qualification.

## Validation boundary

The Settings screenshots above use synthetic release metadata in an isolated
Linux Xvfb session. On 2026-11-12, UI checks verified closing and reopening Settings
during a check and installation, retrying after a failed check or corrupted archive,
minimum-width layout, deferred restart, and restart failure with the same retained
shell PID. The real Linux installer ran with verified local fixture assets in a
private installation directory containing spaces. A replacement-process fixture
verified restart dispatch while the daemon and original shell remained alive;
this does not establish compatibility between two published Desktop versions.
The Windows updater also rejected a corrupted fixture archive before mutation,
then ran the real PowerShell installer successfully with verified local assets
and an installation path containing spaces. Desktop, updater, and CLI checks
passed on Windows (30 tests, one WSL-profile test ignored) and Linux (49 tests),
along with builds, Clippy, formatting, and whitespace checks.
On 2026-11-19, a Linux Xvfb test with a local release fixture verified that
**Later** closed Settings while the same Desktop PID and selected package stayed
active. Reopening Settings preserved the prepared update. **Restart to apply**
then ran the fixture installer, opened the replacement Desktop, and closed the
previous process. The available and prepared screenshots show this test.
An isolated Windows integration test used the published 0.3.2 and 0.3.4 runtime
binaries. After handoff, the host ID, terminal ID, and PowerShell PID survived.
The old package was collected after the last shell exited.

On 2026-11-13, the Windows Settings screenshots above were captured using
local release fixtures in a separate Setup installation. The app rejected a
checksum mismatch, then verified and ran the real Setup. Restart opened the
updated Desktop and restored the existing terminal screen.

`deploy/test_install.py` exercises the actual installers with isolated paths,
including spaces, a synthetic older version, repeat installation, concurrent
installation rejection, corrupted downloads, and a running foreground daemon.
The older executable is a version-probe fixture: this tests installation
transactions, not historical daemon compatibility. Existing daemon handoff tests
cover the protocol. Every subsequent release should also qualify an upgrade from
the previous published release with live terminal sessions.

`deploy/test_native.py` checks Windows Setup install, upgrade from a synthetic earlier
version with a running daemon, and uninstall with retained user state.
`tests/ui/run.py` exercises the packaged Desktop and Agent Deck on Linux,
Windows, and macOS before publication. See the
[UI test commands](../contributing/ci-and-validation.md#desktop-and-agent-deck-ui).
On WSL, run Unix integration tests from a Linux filesystem checkout: fixtures
under a Windows mount can fail the runtime's parent-directory permission checks.

## Agent Deck Qualification

Automated coverage includes retained completed responses, FIFO compaction, persisted
pane ownership, stale slot captures, off-page attention and bounds, request metadata,
notification deduplication and snooze, cross-host rejection, Desktop reconnection,
and activation without replacing an existing registration. The Linux routing fixture
exercises real process exit with the shell still open, relaunch in the same pane,
and explicit pane closure.

The Linux Deck focus fixture clicks cards for two live agent tabs. It verifies
that Desktop comes to the foreground, including from a minimized window, and
that typed input reaches the selected agent's terminal.

On an interactive Windows desktop, run
`cargo test -p corvid-agent-deck-ui --features ui-tests --test windows_tray -- --nocapture`
to check tray reopening. The fixture launches a separate Deck and delivers
the Win32 icon and menu messages. It measures the native window bounds and
styles before and after reopening the mini, moved and resized expanded, and
pinned views.

Windows tests invoke the WinRT activation delegate to verify that it preserves
each toast's notice and that summary clicks open settings for both a visible
and tray-hidden Deck. The background routing test delivers clicks for two
hosts in reverse order and checks exact routing, stale-epoch rejection, and
persisted failure when Desktop is disconnected.

Native popup/click behavior, Explorer restart, startup after login, and installed
package behavior require interactive OS qualification. They must not be inferred
from unit tests. To qualify pane focus on Windows and macOS, generate individual
notices from two agents, hide Deck, minimize Desktop, and activate the notices
from the OS while another app is active. Check that Desktop restores the correct
window and that a typed marker reaches only the selected pane. With Desktop
closed, click another retained notice and check the entry in Agent Deck history
after opening it manually. The explicit native test
`native_notification_reaches_windows_history` verifies delivery through WinRT into
Windows notification-center history and removes its temporary notification and
shortcut. It passed on the development Windows host; visual popup/click behavior
remains unverified because the UI tool could not access its cursor or capture its
monitor. Windows notification architecture follows the
[desktop toast sample](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/DesktopToasts).

Desktop provides [terminal selection, scrollback, and search](../guides/desktop.md#desktop-terminal-selection-and-history).
Windows observes [native agent processes](../guides/desktop.md#windows-quick-start)
launched directly by Corvid or from a Corvid shell.
Desktop's workspace picker watches verified hosts while their terminal views are
detached. In Agent Deck, **Hosts** lists configured monitors and their connection
states. The Deck checks the host identity and limits concurrent inventory
requests to eight. Newly connected hosts contribute their existing agents as
soon as the initial snapshot is ready.

![Agent Deck with synthetic runs on a local host and two SSH hosts](../images/agent-deck/current-runs-multi-host.png)

A card requests the exact run from Desktop through its private, controller-scoped
focus endpoint. If the pane is already open in a Desktop window, that window is
activated. Otherwise Desktop opens the pane and connects to the registered host
if needed. Switching hosts releases the previous pane's writer and keeps its
connection ready for reuse on daemons that support parking. If the focus
endpoint is unavailable or reports a writer conflict on the opening host, Deck
can pass the same request to the Desktop window that opened it.

Windows supports [opt-in provider hooks](../guides/providers.md#windows-hook-setup-and-fixture-coverage).
Desktop and the TUI support read-only attach and explicit writer handoff.
Agent Deck is bundled in [Windows Setup](../guides/release-and-install.md#windows-setup).

## macOS Interactive Validation

On Apple Silicon with macOS 27, the packaged application was exercised with the
local GUI fixes applied. Desktop rendered ANSI colors and Korean, Japanese, and
accented Latin output; keyboard input, paste, Command-F search, and window creation
worked. Quitting and reopening Desktop reattached to the daemon-owned terminal.
The screenshots below contain synthetic terminal output and an empty controller.

![Desktop terminal on macOS](../images/macos/desktop.png)

Before the menu bar panel was introduced, Desktop's **Agents** button launched the
nested Agent Deck application in a floating window. Compact
and expanded views rendered, pin/unpin controls worked, and the expanded window
stayed inside the display's visible area after resizing near its bottom edge.
Hiding the window and reopening it from Desktop preserved the running controller.
Notification permission prompts, multiple displays, and non-Latin IME
composition were not exercised by this session.

![Agent Deck compact view on macOS](../images/macos/agent-deck.png)

![Agent Deck expanded view on macOS](../images/macos/agent-deck-expanded.png)

After integrating the terminal font and artwork changes from #64, local workspace
tests and lints passed. Native tests verified the Menlo default, selecting
and reloading an installed font, restoring the
default, and recovering from an unavailable font. GUI checks exercised Monaco
selection, private preference storage and restoration across an app restart,
joined solid blocks, Braille dots, and Unicode output. Captures in this session
required a window resize to refresh; they establish the rendered result rather
than continuous redraw behavior.

![Terminal font selection on macOS](../images/macos/terminal-font.png)

![Terminal block and Braille rendering on macOS](../images/macos/terminal-art.png)

## Remaining Device Qualification

WSL installation/reconnection still requires the explicitly ignored isolated-WSL
fixture. Real reboot and last-login tests need dedicated machines/accounts.
IME composition, accessibility permissions, notifications, multiple displays,
and hardware GPU behavior require separate device qualification. Synthetic
Unicode input does not validate an OS input method editor.
