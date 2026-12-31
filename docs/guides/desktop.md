# Corvid Desktop Guide

> Covers Linux, Windows, and macOS Desktop configuration, SSH connections, and terminal preferences.
> For platform verification logs and deferred checks, see [Platform Qualification](../qualification/platforms.md).

## Configure and Run

### Linux Desktop quick start

Defaults for Desktop state are `$XDG_STATE_HOME/corvid/companion`, falling back to
`$HOME/.local/state/corvid/companion`. Override with `--state-dir`.

On macOS the default daemon socket directory is scoped to the current boot under
`~/.corvid/`. Desktop state remains under `~/Library/Application Support/Corvid/companion`.

Build the Desktop app with the repository's pinned Rust toolchain and a C/C++
toolchain. On Debian or Ubuntu, install `build-essential`, `ncurses-bin`, `libxcb1-dev`,
`libxkbcommon-dev`, `libxkbcommon-x11-dev`, and `openssh-client`. Run it in an
X11 or XWayland session with Fontconfig and a working Vulkan driver.

```sh
cargo build --locked -p corvid-agent-deck-ui
cargo run --locked -p corvid-desktop
```

Desktop opens a local shell through the local daemon. It reuses a running daemon
or starts its own daemon process from the Desktop executable. It uses the same
runtime directory as the TUI. Open **Settings → Connections** from the command list (`Ctrl+]` then `?`) to select
an SSH alias
from `~/.ssh/config` or enter one. Pass `-- --ssh-alias work-host` to the Cargo
command to open SSH directly.

An explicit connection starts an installed daemon if needed. Desktop asks for
confirmation before installing or updating an SSH daemon. Put the target bundle
in `daemon/` alongside the built
`corvid-desktop` binary. Build the Linux x86_64 bundle with
`bash deploy/linux/package-corvid.sh` from a clean checkout and copy the
generated `x86_64-unknown-linux-musl/` directory. Copy the Windows x64 bundle
from the Windows Desktop ZIP. Desktop uses the sessions, tabs, split panes,
and Corvid Agent Deck described in the Windows quick start.

Desktop and Agent Deck pin GPUI and its platform backends to Zed commit
`2f808b3c2de049ecfdbad0fdb26763cebfcaa3b4`. Corvid's IPC and session tasks
run on Compio (the recommended default async runtime across workspace crates).
GPUI's Linux font selection
can use a text glyph for an explicit VS16 emoji request. Ordinary emoji use
the same system fallback as terminal text.

### Windows quick start

Install the Windows OpenSSH Client and configure an SSH alias with host-key
trust and noninteractive authentication. For example:

```sshconfig
Host work-host
    HostName linux.example.com
    User corvid-user
```

Open `corvid-desktop.exe` to attach to the local Corvid daemon and open its shell.
Open **Settings → Connections** from the command list (`Ctrl+]` then `?`) to browse **Local Terminal**, SSH hosts,
and WSL distributions in a separate window. The list shows concrete
`Host` aliases from `%USERPROFILE%\.ssh\config` and static, unconditional
`Include` files. Use **Refresh** after editing the config, or enter an alias
manually.

Open the workspace picker with the host/workspace button or `Ctrl+]` then `w`. It
groups workspaces under Local, configured SSH aliases, and installed WSL
distributions. Connections already known to Desktop appear alongside configured
ones. Expand a machine to look up its workspaces through a read-only connection
to its running Corvid daemon. Use **Direct** on a machine row to open a direct
terminal without a daemon, use **+** to create a new daemon workspace (starting
or installing the daemon if needed), or select **Corvid daemon** when no
workspaces exist to start, install, or open the daemon directly.

Desktop watches up to eight detached hosts for session and agent changes. If a
watch loses the connection, Desktop marks its last workspace list **Cached**.
The watch checks the previously verified host ID and holds no writer lease.
Select a workspace to open it directly. Switching connections detaches the
current view and keeps its daemon's terminals running.
You can also launch with `--ssh-alias work-host`.

On Windows, **Settings → Connections → WSL** lists installed distributions.
Select a distribution
to connect as its default Linux user, or launch with
`corvid-desktop.exe --wsl-distribution Ubuntu`. **Refresh** reloads the distribution
list. Desktop runs the terminal relay and control watch through `wsl.exe` stdio.
Tabs, split panes, Corvid Agent Deck, detach, and daemon-replacement reconnection use the
same session behavior as other connections.

WSL setup reuses the Linux daemon bundle beside Desktop. It asks before installing
to the unified managed daemon store (`daemon-bin/<version>/<target>/corvidd` under
the Linux daemon state directory) or upgrading an older managed installation. Daemon
metadata stays in the distribution's Linux state directory. Existing standalone `corvidd`
PATH installations are reused as externally managed daemons, while hosts with only the
`corvid` CLI on PATH can still install and upgrade `corvidd` in the managed store.
Installation requires the Linux x86_64 bundle described above. `--wsl-distribution` and
`--ssh-alias` select mutually exclusive destinations.
WSL connections honor an explicit `CORVID_RUNTIME_DIR` and otherwise use
`$XDG_RUNTIME_DIR/corvid` when its directory and parents pass Corvid's checks.
If WSLg supplies an unsafe or missing runtime path, Corvid uses its private boot-scoped
directory (`~/.corvid/r-<boot_id[:23]>`) for connections, startup, and upgrades.
Local `corvid` and `corvidd` commands run inside WSL apply the same fallback rule so
Desktop WSL connections and local WSL TUI sessions share the same daemon.

An explicit Desktop connection detects the host OS and starts an installed
Corvid daemon if needed. When Desktop finds a fresh Linux x86_64 or Windows x64
host and has the matching bundle, it shows the SSH alias and asks before
installing and connecting. The transfer uses SSH stdin, verifies size and
SHA-256 on both sides, and checks that the installation is still absent.
Canceling the dialog ends the connection attempt.

On an explicit SSH or WSL connection, Desktop checks a managed installation's
version even when the daemon accepts the connection. It offers an update from
its matching bundle when the installed version is older. Cancel keeps the
working connection; an unavailable or invalid bundle is reported without
discarding that connection. Automatic reconnections do not prompt for updates.
Equal or newer installations are retained without an update prompt.
Desktop also offers updates when a managed daemon is stopped or reports a
version problem. Canceling those required setup dialogs ends the connection attempt.
The confirmation shows the installed and bundled versions. On Linux and Windows,
a running daemon with terminal-host support preserves live shells and screen state
through the replacement. Clients detach and establish fresh input routes.
An active paste or unfinished view operation must finish first.
After a successful update, Desktop
connects to the updated daemon. For a standalone `corvidd` PATH installation, use its
existing installation method and reconnect; hosts with only the `corvid` CLI on PATH
can install and upgrade `corvidd` in the managed store directly from Desktop.
Existing provider processes retain their old observer environment; restart those
agents to enable updated notification collection after a daemon upgrade.

Linux provisioning uses a POSIX shell and Linux core utilities. The binary
is installed at `${XDG_STATE_HOME:-$HOME/.local/state}/corvid/daemon-bin/<version>/<target>/corvidd`.
Windows provisioning uses Windows PowerShell 5.1 and the system `tar.exe` through OpenSSH. It installs at
`%LOCALAPPDATA%\Corvid\daemon\daemon-bin\<version>\<target>\corvidd.exe` with an ACL for
the SSH user. The Windows
daemon runs outside the SSH session job and uses the same runtime and state
paths as the local Windows TUI.

Linux and macOS bootstrap validation uses the `C` locale internally and
restores the incoming locale before launching or upgrading Corvid. Desktop's
OpenSSH process inherits the client locale, which OpenSSH can forward according
to its configuration.

New default shells on Linux and macOS keep a working UTF-8 locale. If the
inherited character encoding is unusable for UTF-8, Corvid uses an available
UTF-8 locale for the shell's character handling. This prevents zsh
autosuggestions from drawing duplicate-looking characters after a Unicode
prompt, even if SSH supplies no locale. An existing shell keeps its startup
environment. Open a new terminal after updating the remote daemon, or use
`unset LC_ALL; exec zsh` at an idle prompt if the remaining locale is UTF-8.

On Linux, the SSH launch commands use `CORVID_RUNTIME_DIR` or `XDG_RUNTIME_DIR` when
configured. Otherwise Desktop uses a private directory under
`~/.corvid/` scoped to the current Linux boot. An existing installation
is reused. An older daemon without terminal-host support needs one initial idle
upgrade or manual restart. Subsequent terminals can survive planned replacements.
For deployments that need the daemon to survive the host's last-login policy,
see [systemd deployment](../guides/daemon.md#run-under-systemd).

Desktop connects to the daemon through `corvid terminal-relay` and uses
`corvid control --stdio` for the authoritative layout and agent watch.
The initial attach joins a live pane in the default session or opens its shell.

Open the workspace picker and click **+** next to Local, an OpenSSH alias, or a
WSL distribution. The popup starts focused in the folder path input at that
machine's home folder with a trailing separator so you can immediately type to
filter subfolders (case-insensitive prefix and substring matching). Press Tab
to complete the longest common prefix or enter the highlighted folder, keeping
focus in the path input for continuous drill-down. Use ↑ and ↓ to select a
folder, → (at the end of the input) or Alt+→ to enter it, Alt+← or Alt+↑ to go
up to the parent (reselecting the folder you left), Ctrl+W or Alt+Backspace to
delete a path segment, Ctrl+H to toggle hidden folders, and Shift+Tab to move
between the path and workspace name fields. Click any breadcrumb segment to jump
directly to an ancestor directory. Press Enter to open a filtered or explicitly
selected folder, or to create the workspace when a folder path is ready; press
Ctrl+Enter (Cmd+Enter on macOS) to create immediately from any step, and Esc to
return to the picker. Home and relative paths are resolved on the selected
machine. Choose **Use default** for the usual starting location. Desktop opens
the first terminal when you choose **Create**.
A chosen folder also becomes the default for new tabs and splits, and the daemon
saves it across restarts.

**+ → New tab** creates
a shell within the selected workspace. Click a pane to focus it. Other live
panes in the same tab show read-only previews. Desktop and
TUI clients using pane writers can operate different panes in the same
workspace. An active pane has one writer. Select a workspace in Desktop's picker
and use **Open in new tab**, or run `corvid attach --new-tab NAME` in the TUI,
to open a separate tab while another client is writing. **⋯ → Detach** and window close
release the writer and keep PTYs running while the daemon survives.
Use `exit` in a shell to end that PTY.

Desktop automatically restores its terminal windows. Each window remembers its last
successful Local, SSH, or WSL connection and the selected workspace, tab, and pane
for each connection. **⋯ → New window** opens a workspace picker without changing
another window's selection. **⋯ → Quit Corvid Desktop** also appears in command search and exits the current
Desktop process and preserves all its terminal windows. Closing an individual window
removes it from restoration; closing the last terminal window exits and preserves it.
Settings windows are not restored. No named profile or extra workspace concept is needed.

Opening a connection in a window with no saved view for it tries to restore the
selection last saved for that connection across Desktop windows.

Opening a workspace from the picker prefers its last focused live pane. If that
pane is unavailable, Desktop tries another eligible pane in the same tab, then
uses the usual workspace selection. This history is shared across Desktop windows,
including after the window that last used the workspace closes.

Relaunching Desktop reopens saved windows that are not already open in another process.
Launching again while all saved windows are open creates a new picker window. An explicit
`--ssh-alias` or `--wsl-distribution` opens only that destination, using an available saved
window for it when possible. Other saved windows remain available for the next normal launch.
The saved host ID must match the new authenticated daemon connection. A failed remote
connection remains selected so it can be retried or changed through Settings.

Restoration reads a fresh layout snapshot. If the pane was deleted, Desktop chooses
the first remaining pane in its tab; if the tab was deleted, it chooses the first tab
in the same workspace. A removed workspace opens the workspace picker. When the
selected pane is empty and has a verified saved conversation, Desktop resumes that
conversation. Existing terminals keep their processes and writer ownership during
saved-window recovery.

If the selected conversation cannot be recovered, Desktop shows the pane error
and offers **Restore / retry agent session** and **Open shell**. Choose **⋯ →
Restore workspace agent sessions** to restore the verified conversations in other
empty panes. These actions use the daemon's `RestoreAgents` command.
See [saved conversation restoration](../guides/daemon.md#restore-saved-agent-conversations)
for provider setup, identity rules, and unsupported conversation transitions.

These preferences are independent of TUI navigation and daemon metadata. Desktop
stores a private, schema-versioned window list in `desktop-view/windows.json`,
window navigation in `desktop-view/windows/<internal-id>/view.json`, and shared
workspace focus in `desktop-view/workspace-focus/view.json` below its `--state-dir`
(by default `%LOCALAPPDATA%\Corvid\companion` on Windows or
`$XDG_STATE_HOME/corvid/companion`, falling back to `~/.local/state/corvid/companion`,
on Linux). Writes are coalesced for 250 ms off the UI thread and flushed on clean
disconnect or exit. The previous valid file is retained as `view.json.bak`; corrupt
files recover from that backup, and unsupported schemas remain untouched. Only
connection labels, host identity, and layout IDs are stored, never terminal content
or input routes. Up to 32 windows and 64 connection targets per window are retained.
The previous shared `desktop-view/view.json` is imported into the first window once
and left intact. Per-window process locks prevent simultaneous launches from restoring
the same window. An interrupted process leaves its windows available for the next launch.
Each workspace window also persists its placement (windowed/maximized/fullscreen mode,
normal bounds, and display identity) separately in
`desktop-view/windows/<internal-id>/placement.json` alongside a fallback
`desktop-view/last-placement.json` for newly opened windows (such as reopening after
closing the last window on macOS). Before applying saved placement, Desktop validates
the bounds against the current monitor layout—clamping into the matched display's visible
work area, translating relative offsets if a monitor moved, and falling back to centered
placement on the primary display when a previously used monitor is disconnected.
On Linux, Wayland compositors and some X11 window managers (such as Openbox) still control
initial `(x, y)` coordinates while honoring restored size and maximized/fullscreen state.
Auxiliary Settings and Plugins windows remain centered.

![Desktop's New window and Quit menu](../images/desktop-window-menu.png)

Press `Ctrl+Shift+P` (`Cmd+Shift+P` on macOS) or `⋯ → Commands…` to open the
searchable Command Palette for workspace, tab, pane, terminal, and plugin
commands (including per-agent launch commands such as `AI Agents: Launch Claude Code`,
`AI Agents: Launch Codex`, and `AI Agents: Launch Antigravity`), or press `Ctrl+]` to
start a leader command (`w` for workspaces, `t` for tabs, `p` for panes, or `?` for
the Command Palette). Click a tab to return to the pane you last used in it, or
click inside a pane to focus it.

The keyboard modes match the TUI. Press `Ctrl+]` then `t` to highlight a tab in
the tab bar. Browse with the arrow keys or `h`/`l` to preview each tab's live
terminal contents. Enter focuses the highlighted tab and enables input. Esc
restores the original tab and input focus. Press `n` to open a tab, `r` to rename
the highlighted tab, or `x` to
close the highlighted tab and its terminals. Press
`Ctrl+]` then `p` and use the arrow keys or `h`/`j`/`k`/`l` to browse the pane
layout. Press Enter to focus, `r` or `d` to split, or `x` to close the
highlighted pane and its terminal. Esc cancels pane mode.

On the Korean Dubeolsik layout, use the same key positions for these commands.
The shortcut hints use English labels.

Tab previews over SSH are available when the remote daemon advertises
`tab_preview.v1`. Enter can still focus the highlighted tab on an older daemon.

![Desktop previewing the Editor terminal while Tests retains input focus](../images/workspace-navigation/desktop-tab-mode.png)

![Desktop pane mode with Editor highlighted while Logs stays focused](../images/workspace-navigation/desktop.png)

Keyboard `x` closes the highlighted target immediately. The **×** buttons
open a confirmation. Closing the last pane also closes its tab. Use
**Detach** to keep terminals and jobs running.

Each pane follows its terminal's OSC 0/2 title in real time and uses `Pane N`
until the terminal supplies a title. An automatic tab follows its only pane's
title, or uses `Tab N` for a split tab, where N is the tab's workspace position.
`Ctrl+]` then `t` then `r`, the Command Palette (**Rename tab**), and **⋯ → Rename tab…** set a tab's name. That name
survives splits and restarts. Save an empty name or choose **Use automatic title**
to restore the tab's automatic name. Renaming requires a daemon advertising
`view_titles.v1`.

The daemon records terminal titles and publishes them through the workspace
subscription. Desktop receives that subscription on a dedicated thread, so ANSI
parsing and writer I/O cannot stall title delivery. The bounded client queue
applies backpressure during short bursts; a persistently stalled consumer still
requires a fresh snapshot. Failed subscriptions retry after 100 ms with exponential
backoff capped at three seconds, preserving host and daemon-epoch validation.
Reattachment restores the recorded title without waiting for another OSC sequence.

On 2026-11-12, isolated Linux Desktop GUI checks verified the previous rename shortcuts,
manual-name precedence during subsequent OSC changes, split-tab numbering,
single-pane title restoration after closing a split, and the automatic-title
button. Opening the editor preserved the PTY dimensions. Native Windows ConPTY
tests covered typed Korean and emoji, pasted newlines, title overrides, splitting
and closing, and manual-name/title recovery through daemon replacement. Native
Windows Desktop GUI and IME composition were not exercised in these checks.

Desktop keeps navigation in one compact row. Terminals use a subtle 4px inner
padding without extra pane title bars or outer borders, and normal attachment
does not add a bottom status bar. Split panes are separated only by 1px dividers;
inactive panes are subtly dimmed, hovering a split pane reveals a top-right
close button, and pane mode highlights the selected target pane.
Reconnection, synchronization, and error states remain visible. The workspace
picker and action menus overlay the terminal without resizing its PTY; Escape
returns focus to the terminal. Type to filter by machine and workspace name.
Use Up/Down to move, Left/Right to collapse or expand a machine, and Enter to
activate a row. The list also scrolls with the mouse.

Choose **Search terminal history** from the command list to search the focused pane.
**Expand or restore active pane** toggles the pane locally. Settings opens a reusable separate window with
Connections, Terminal, Shortcuts, Agents, and About & updates. Closing
settings keeps the terminal attached; closing the terminal window also closes
its settings window. View preferences currently last for that window's lifetime.

On 2026-11-12, the terminal-first layout was exercised under Linux Xvfb with
an isolated real daemon. Settings creation, reuse, close/reopen, workspace
search (including empty results), split, pane expansion/restoration, and focus
mode were checked. Closing the picker restored terminal input; opening settings
and the picker kept the selected PTY at the same dimensions. Closing the terminal
window also closed settings. The Windows
workspace tests and Linux routing and interactive TTY suites passed. Native
Windows GUI interaction for this layout has not yet been verified.

Open an existing pane in Desktop, or run `corvid attach` from another machine,
to continue typing in the same terminal. An ordinary attach selects the most
recently connected writer's pane in the selected workspace; pass `--workspace`,
`--tab`, and `--pane` to target a specific pane. Desktop pane clicks also resume
panes held by another client. The previous client detaches, the shell and agents
keep running, and the new client's viewport becomes the terminal size. Retry
if a paste is in progress. `--takeover` remains an explicit alias for attaching
to an existing terminal without creating a shell.
Automatic resume requires a daemon advertising `attach.resume.v1`; older daemons
retain their attach behavior and may require `--takeover` or an upgrade.

There is no Observe mode, read-only attach, or writer-handoff preference.
Different panes remain independently editable by different clients. A pane has
one input owner at a time, and the daemon rejects input from retired routes.
Automatic Desktop reconnection does not take a pane back from another client.
External agent-focus controls cannot transfer input ownership.

Desktop tries to recover an SSH connection for up to 60 seconds
after a detected interruption. When retries stop, choose **Reconnect** in the
Desktop terminal window after the host is reachable. Desktop reconnects to the
same pane and uses saved conversation recovery if the host rebooted. For a TUI launched inside a separate SSH terminal,
reopen that SSH connection and run `corvid attach`.

A writer can use **⋯ → Disconnect other clients** in Desktop or
Ctrl-] then uppercase D in the TUI. This detaches other interactive clients
currently viewing that session. Shells, agents, and clients viewing other
workspaces continue running.

Open **Agents** via `Ctrl+Shift+P` (`Cmd+Shift+P` on macOS), **⋯ → Plugins…**, **Ctrl+] Commands**, or **Settings → Agents → Open Agents**
to see the daemon's observed Codex and Claude Code activity, including
**Working**, **Input needed**, and **Response observed**.
Activity lists and card management stay in the separate Agents window, while native OS notification settings live in Desktop under **Settings → Notifications**. Click a live agent's key to open its pane
in Desktop. See the
[provider setup](../qualification/providers.md) for hook coverage.

For native Windows process observation, launch the agent in a new Corvid tab:

```powershell
corvid attach --new-tab Codex -- codex
corvid attach --new-tab Claude -- claude
```

The daemon resolves `codex.exe` or `claude.exe` on its PATH. The Deck can
show the run and its exact pane once Desktop attaches to the workspace.
The Windows adapter also observes native `codex.exe` and `claude.exe`
processes started inside a Corvid shell, including through a launcher that
keeps the process ancestry intact. It checks ancestry back to the owned ConPTY
child and keeps a handle to each observed agent. The host samples once a
second, so a process that starts and exits between samples may be missed.
The adapter reports process state and exit status.

### Windows state settings

Desktop state defaults to `%LOCALAPPDATA%\Corvid\companion`. With a custom
`--state-dir`, pass an absolute directory on a local fixed drive with
persistent ACLs granting access only to the current user.

### Windows packaging

For published packages and update behavior, use the
[release distribution guide](../guides/release-and-install.md). The current packaging
command produces versioned Desktop and TUI archives with installation metadata.

Windows source builds require the pinned MSVC Rust toolchain and the Windows
SDK for the GUI. GPUI compiles the Direct3D shaders during native Windows
builds. Cargo builds the Protobuf schema using `protox`.

Set `$env:CORVID_MACOS_RUNTIME` to a macOS runtime artifact directory from the same
revision. Supply the other architecture's Linux and Windows runtimes via
`CORVID_LINUX_ARM64_RUNTIME` and `CORVID_WINDOWS_ARM64_RUNTIME` on x64, or
`CORVID_LINUX_X64_RUNTIME` and `CORVID_WINDOWS_X64_RUNTIME` on ARM64.
From the repository root on Windows x64 or ARM64, run `cargo build-desktop` to
build the Linux and Windows runtimes and assemble the Windows packages. Python 3.11 or later must be
available as `python`; the Linux runtime is built in the `Ubuntu` WSL
distribution by default. Select another distribution with
`cargo build-desktop Ubuntu-24.04`.

In WSL, install Rust with rustup and the native build tools, then add the
static Linux target:

```sh
sudo apt-get update
sudo apt-get install build-essential git ncurses-bin binutils musl-tools python3
rustup target add x86_64-unknown-linux-musl
```

The packager writes versioned `corvid-desktop-VERSION-x86_64-pc-windows-msvc.zip`
and `corvid-tui-VERSION-x86_64-pc-windows-msvc.zip` archives under
`target/windows-dist`, or the corresponding `CARGO_TARGET_DIR`. The Desktop
archive contains `corvid.exe`, `corvid-desktop.exe`, the license, launchers,
and package metadata. Corvid Agent Deck
is under `plugins/agent-deck/`; `-WithoutAgentDeck` is available for local
packaging through `Package-Corvid.ps1`.

Linux, Windows, and macOS daemon bundles are under `daemon/TARGET/`, with manifests
containing version, target, source revision, size, and SHA-256. Keep these
directories beside Desktop for SSH and WSL provisioning. Packaged Desktop
starts its adjacent native `corvid` runtime when a local daemon is needed.
Source builds retain the Desktop executable helper path.

For a separate Linux build host, run `bash deploy/linux/package-corvid.sh`
from the same source revision. Pass the resulting
`target/linux-dist/x86_64-unknown-linux-musl/` directory to
`Package-Corvid.ps1 -LinuxDaemonDirectory PATH`. An already built Windows
runtime can also be supplied with `-WindowsDaemonDirectory PATH`.

The **Package Corvid** workflow builds all five runtimes before assembling the
ten Desktop/TUI archives, x64 and ARM64 Windows Setup, and the macOS DMG. Main-branch and manual runs produce the
`release-assets` workflow artifact. Version tags publish a GitHub Release only
after all platform checks and package assembly succeed. See the
[distribution guide](../guides/release-and-install.md#build-and-publish) for details.

## Windows process and state ownership

Desktop attaches to the Linux daemon as an interactive writer and watches its
layout and agent observations through a separate control connection.

```mermaid
flowchart LR
    subgraph Windows
        Desktop["corvid-desktop.exe"]
        Plugins["corvid-ai-agents / corvid-agent-deck"]
        Desktop -->|"ExtensionHost / Hub"| Plugins
    end
    subgraph Linux
        WriterRelay["corvid terminal-relay"]
        Relay["corvid control --stdio"]
        TUI["corvid attach"]
        Daemon["corvid daemon"]
        Agent["Coding agent CLI"]
        Relay -->|"Unix control socket"| Daemon
        WriterRelay -->|"Unix client socket"| Daemon
        TUI -->|"Unix client socket"| Daemon
        Daemon -->|"PTY"| Agent
    end
    Desktop -->|"SSH writer"| WriterRelay
    Desktop -->|"SSH snapshot watch"| Relay
```

| Component | Responsibility | Source |
| --- | --- | --- |
| Linux daemon | Owns PTYs, workspaces, writer leases, agent state, and the authoritative snapshot. | [corvid-daemon](../../crates/corvid-daemon/src/lib.rs) |
| SSH client and relay | Carry the interactive TUI and control connections. The control connection uses `corvid control --stdio` directly or through the remote Corvid launcher. | [corvid-client](../../crates/corvid-client/src/lib.rs) |
| Desktop app | Attaches as a writer to the daemon, displays its tabs and split panes, owns unified native OS notifications (`Settings → Notifications`), hosts ExtensionHost/Hub plugins, and opens agent panes requested by Corvid Agent Deck. | [corvid-desktop](../../crates/corvid-desktop/src/main.rs) |
| Corvid Agent Deck | Displays slots and queue as a Desktop-hosted `ui-surface` plugin, watches attention via `corvid.ai-agents`, and owns its Windows tray and macOS menu-bar status icon. | [corvid-agent-deck](../../plugins/agent-deck/src/main.rs) |
| Wire contract | Defines the bounded Protobuf messages shared by daemon and client connections. | [corvid.proto](../../crates/corvid-protocol/proto/corvid.proto) |

The Linux PTYs and
agents survive the loss of the Windows connection while the daemon and
its host remain alive.

### Planned desktop convergence

The former Agent Board is now **Corvid Agent Deck**, a Desktop-hosted `ui-surface` plugin with a Windows system tray icon, macOS menu-bar panel, and packaged icon, while Corvid Desktop handles unified native OS notifications (**Settings → Notifications**). See
[Agent Deck](../guides/agent-deck.md) for implemented deck behavior and
platform notes.

### Native OS notifications

Corvid Desktop owns unified native OS notifications across terminal OSC events (`OSC 9`, `OSC 777;notify`, `OSC 99`), observed daemon agent attention (questions/approvals, new responses, and errors), and plugins holding `ui.notifications`:

- **macOS**: Uses `UNUserNotificationCenter` inside the bundled `Corvid.app`. Unbundled launches (such as `cargo run`) cannot register a bundle identifier with `UNUserNotificationCenter` and mark notifications unavailable without an `osascript` fallback. Notification permission is controlled in System Settings.
- **Windows**: Uses WinRT `ToastNotificationManager` with the shared `Corvid.Desktop` `AppUserModelID`.
- **Linux**: Connects directly over D-Bus to `org.freedesktop.Notifications` (`zbus`) and adapts sound and click-to-focus support from `GetCapabilities`.
- **Suppression & routing**: Terminal and attention notifications only fire when the target pane or window is inactive, clear automatically when resolved or focused, and route clicks directly to the target terminal pane, window, or plugin action.
- **Settings**: **Settings → Notifications** persists preferences privately in `desktop-preferences/notifications.json` (`OS notifications`, `Terminal OSC notifications (OSC 9 / 777 / 99)`, `Plugin notifications`, `Questions and approvals`, `New responses`, `Errors`, `Play notification sound` when supported, `Pause for 1 hour` / `Resume notifications`, `Send test notification`, and **System status**).

Desktop and the TUI attach to the same daemon-managed multiplexer and share
workspace, tab, and pane semantics (creation, selection, split, resize, close,
detach, and exit lifecycle) along with core `Ctrl-]` navigation keybindings.
Their visual UI, chrome, and feature sets are optimized independently for
graphical workspaces versus headless terminal environments. Closing a
presentation window and explicitly ending a terminal remain distinct operations
under the daemon ownership contract.

Both clients create tabs and split or select panes on the daemon. Use the
[shared behavior contract](../contributing/presentation-ux.md#shared-tui-and-gui-behavior)
and acceptance case A32 to verify domain and lifecycle compatibility across both
clients.

### Desktop appearance and terminal font

Use **Ctrl+=**, **Ctrl+-**, and **Ctrl+0** to enlarge, reduce, or reset the
terminal font in all Desktop panes. Use **Cmd** in place of **Ctrl** on macOS.
The shortcuts leave the app's menus and controls the same size.

Open **Settings → Appearance** to adjust the app scale or the terminal font
size separately. App scale applies to the workspace and Settings, including
terminal text. The terminal font setting is the base size at 100% app scale.
Both choices are saved for the next launch.

Open **Settings → Terminal** to choose an installed monospaced font or restore
the default. The choice applies to all Desktop terminal panes and is saved for
the next launch. Desktop uses the default if the saved font is unavailable.

![Terminal font choices in Corvid Desktop Settings](../images/desktop-terminal-font.jpg)

### Desktop terminal selection and history

When a live pane has focus, Desktop handles its own shortcuts and forwards
the remaining terminal input to the pane. For example, Claude Code can bind
**Shift+Enter** to insert a newline and **Enter** to submit. **Ctrl+V** goes
to the running program. Use **Ctrl+Shift+V** (or **Cmd+V** on macOS) to paste
from the system clipboard. Keyboard layout and IME text are sent on commit.

Drag across terminal cells and press **Ctrl+Shift+C** to copy the selection.
The selected cells stay stable while new output arrives. Escape or typing
returns a live selection to the current screen.

In **Settings → Terminal**, **Allow terminal apps to copy to the clipboard**
lets programs in the focused pane copy text to your desktop via OSC 52,
including programs running on a Corvid SSH host. This setting is enabled by
default and can be turned off there. Corvid accepts UTF-8 text writes up to
64 KiB to the system clipboard.

![Terminal settings with application clipboard writes enabled](../images/desktop-terminal-clipboard.png)


Hover over a URL in the focused terminal pane to see a dotted underline.
**Ctrl+click** the URL to open it in its registered local app. On macOS,
**Cmd+click** also works. Desktop recognizes `http:`, `https:`, `mailto:` and
`vscode://` links. In history, use a URL that fits within a single row.

![A dotted underline under a hovered terminal URL](../images/desktop-terminal-url-hover.png)

Dragging files or folders onto a focused terminal pane pastes shell-escaped
paths by default for shells and agents. When the active terminal application
registers for Kitty Drag and Drop (`OSC 72`), Desktop sends hover coordinates
(`t=m`), drop notifications (`t=M`), and streams `text/uri-list`, file bytes
(up to 16 MiB), or remote directory entries over the PTY—including across
Direct SSH and Daemon SSH connections.

In the focused pane, an application that requests mouse reporting receives the
wheel directly. On the alternate screen without mouse reporting, wheel steps
send Up or Down in the application's cursor-key mode. In the primary screen,
scrolling up browses older output even while a program is running. The view
stays anchored as new output arrives. Typing while browsing with the wheel
returns to live input and delivers the first keystroke or composed text.

**Browse terminal history** from the command list opens history.
**Search terminal history** searches rendered
rows. Enter and Shift+Enter cycle through matches. The wheel and navigation
keys move through history. Reaching the bottom, or pressing **End**, returns to
the live pane. Remaining motion from the same gesture stays with its original
view. Escape clears a selection first, then closes history.

History captures text and terminal colors and attributes within a combined
2,048-row and 192 KiB limit. Older terminal hosts can supply plain text;
without screen-mode metadata the wheel uses the host's shell confirmation.
Explicit history remains available over the attached session. Opening history
keeps the PTY dimensions and writer route.

### Desktop redraw performance

Desktop batches terminal backgrounds and glyphs into two scene layers, with the
cursor and IME composition above them. This avoids inserting a separate GPUI
bounds-tree layer for every short text span on each redraw. Font fallback,
cell positions, colors, and underline styling still come from the terminal cells.

Run the native, synthetic redraw probe on Windows or an X11 display:

```sh
cargo test --locked --release -p corvid-desktop native_agent_redraw -- --ignored --nocapture
```

The probe opens an isolated window with ASCII, Korean, combining text, emoji,
box-drawing characters, and styled backgrounds. It updates one row for 90 frames
and reports CPU preparation/paint times after five warm-up frames. Set
`CORVID_RENDER_PROBE_PREVIEW=1` to leave the window open for visual inspection;
close it after the updates finish. It never connects to a daemon or sends input.

On 2026-11-13, Windows release-build comparisons of the 3,371-span fixture measured
median/p95 CPU preparation and paint times of 3.02/3.31 ms before batching and
1.61/1.91 ms after batching. The native preview verified Korean, combining marks,
emoji, colored backgrounds, inverse text, bold, italic, underline, and the cursor.
These measurements exclude GPU presentation and SSH latency; they do not establish
the cause or resolution of the original Claude Code SSH freeze in
[issue #23](https://github.com/DosangGu/corvid/issues/23).

![Synthetic native rendering probe](../images/desktop-terminal/rendering-probe.png)

## Built-in Agents window

Open a local or SSH terminal in Desktop and choose **Agents** in the top bar
(or **Settings → Agents → Open Agents**). Agent Deck runs as a Desktop-hosted
`ui-surface` plugin communicating over the ExtensionHost and Hub bus.
On Linux Agent Deck requires `XDG_RUNTIME_DIR`.

Desktop archives include Agent Deck as a built-in Desktop-hosted plugin. For source builds, run
`cargo build --locked -p corvid-agent-deck-ui -p corvid-ai-agents` so Desktop discovers
the plugin manifests and executables next to itself or in the workspace. Linux uses
the same X11 or XWayland and Vulkan requirements as Corvid Desktop.

Click a key in **Deck** or an agent in **Queue** to
focus its pane and bring Desktop forward. With a working tray and Always on top
disabled, a successful focus hides the Deck. Linux keeps its window available.
**Acknowledge alert** marks that alert seen. Answer questions and grant
permissions in the terminal. A completed response keeps its card. When the
daemon confirms that the agent process exited, Deck removes its card even if
the pane stays open. Additional agents queue in arrival order. Process exit and
pane closure shift following cards forward and fill vacancies from the queue.
Pins follow their cards.

On Windows, closing the Deck window hides it to the tray; use
**Quit Corvid Agent Deck** from the tray menu to exit. On Linux, Agent Deck has
no tray icon and closing its window exits. Native OS notification settings and delivery live in Corvid Desktop (**Settings → Notifications**). Details and limits are
in [Agent Deck](../guides/agent-deck.md).

On disconnection the board keeps the last snapshot visible and disables its
actions. Reconnection loads a fresh snapshot.

## macOS

## Runtime and desktop behavior

| Data | Default location |
| --- | --- |
| Unix sockets | `~/.corvid/r-BOOT_PREFIX/` (changes each boot) |
| Daemon state | `~/Library/Application Support/Corvid/daemon/` |
| TUI views | `~/Library/Application Support/Corvid/clients/` |
| Desktop state and views | `~/Library/Application Support/Corvid/companion/` |
| Script installations | `~/Library/Application Support/Corvid/install/PRODUCT/` |

`CORVID_RUNTIME_DIR`, `--runtime-dir`, and explicit state paths remain available.
Socket paths must fit Darwin's Unix socket limit, and runtime directories require
private ownership and non-writable ancestors. Keep custom runtime paths short;
world-writable `/tmp` and symlinked ancestors are deliberately rejected. Sockets
verify both UID and the kernel-provided peer PID. Process observations use libproc
and sysctl with boot identity and process birth-time checks; inaccessible or
changed process evidence fails closed.
The daemon uses the shared [process observation contract](../qualification/daemon-and-runtime.md#verification),
retaining Darwin's PID/birth revalidation rather than assuming a procfs handle.

Desktop imports PATH from the user's interactive login shell before starting its
workers, with a bounded timeout. This finds Homebrew and user-installed agents when
launched from Finder. It uses the user's configured login shell for new PTYs.
Command-C/V/F copy, paste, and search terminal history; Command-W closes the
window, Command-Q quits Desktop, and Command-Shift-N opens a window. Closing the
last window keeps the application running; clicking its Dock icon opens another.
Quitting Desktop leaves daemon-owned PTYs running. Existing composed-text input
and terminal Control-key encoding remain in use.

Agent Deck opens in a panel under its menu bar icon. Click the icon to toggle
it, or right-click to open Agent Deck or quit. The panel follows the system appearance,
uses Liquid Glass on macOS 26 and later and the popover material on macOS 15,
and uses a solid system background when Reduce Transparency is enabled.
Desktop handles native OS notifications in the bundled `Corvid.app` through `UNUserNotificationCenter` (see **Settings → Notifications**).

## Build and validate

Install Rust using rustup and full Xcode, select it with `xcode-select`, and accept
its license. Desktop/Deck need the Metal compiler. New Xcode installations may
require `xcodebuild -downloadComponent MetalToolchain`. `/usr/bin/tic` compiles the
bundled terminfo, including Darwin's hexadecimal directory layout. Python 3.11+
is required for packaging and package tests.

All macOS GPUI applications enable the `font-kit` feature. Without it, GPUI
uses a placeholder text backend that opens windows but draws no glyphs. Desktop
defaults to the system-provided Menlo font for terminal cells. **Settings →
Terminal** lists installed monospaced fonts; the choice is saved privately in
`desktop-preferences/terminal.json` under the Desktop state directory. An
unavailable saved font falls back to Menlo. The `macos_text` test checks native
font metrics, font discovery, preference persistence, and fallback on the process
main thread, as required by AppKit.

```sh
export MACOSX_DEPLOYMENT_TARGET=15.0
mkdir -p "$HOME/.corvid-tests"
chmod 700 "$HOME/.corvid-tests"
export TMPDIR="$HOME/.corvid-tests"
cargo build --locked --workspace
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
git diff --check
```

With the pinned Rust toolchain on macOS 27, disable release build-dependency
stripping (`CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none`) to avoid
[Rust's Mach-O alignment bug](https://github.com/rust-lang/rust/issues/157750).
The macOS packaging script sets this workaround. Use the Metal toolchain's
`TOOLCHAINS` identifier if `xcrun -sdk macosx metal --version` still selects an
unavailable compiler after downloading it.

Commit the build inputs before making a release package. Obtain Linux and Windows
runtime artifacts built from **the same revision**, then run:

```sh
cargo build-desktop /path/to/linux-x64 /path/to/windows-x64 /path/to/linux-arm64 /path/to/windows-arm64
```

Official release builds sign and notarize macOS binaries, `Corvid.app`, and the
DMG via the `macos-signing` GitHub Environment (`CORVID_MACOS_SIGN_IDENTITY`,
`CORVID_MACOS_NOTARIZE=1`, and `CORVID_APPLE_API_KEY_{PATH,ID,ISSUER_ID}`).
Local builds without those environment variables remain ad-hoc signed.

CI uses the default Xcode on the `macos-latest` Apple Silicon image for runtime
and workspace tests, installer version switching and corruption rejection,
nested code signatures, and the packaged Desktop and Agent Deck windows. The
DMG check verifies that Agent Deck was built with a macOS 26 or later SDK and
targets macOS 15.0. Testing on older macOS versions, OS permission prompts,
multiple monitors, and non-Latin IME interaction requires separate qualification.
