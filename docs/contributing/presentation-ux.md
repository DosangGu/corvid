# Presentation UX

Desktop and TUI should provide as close to the same user experience as
practical. Review both clients when changing a user-facing workflow and keep
their keyboard interactions, defaults, feedback, and outcomes aligned. Use
platform-appropriate presentation. Document any necessary differences, such
as SSH connection setup or platform limitations, and explain them in the PR.

## Shared TUI and GUI Behavior

Desktop and TUI aim to provide the same user experience wherever practical.
Keep workflows, keyboard interactions, defaults, feedback, and outcomes
aligned across both clients. Use idiomatic graphical and terminal controls.
Document differences caused by SSH setup, platform capabilities, or other
constraints so users know what to expect in each client. Presentation code
maps gestures to shared domain operations, and the execution daemon remains the
authority for accepted state changes and terminal lifetimes.

| Area | Shared behavior |
|---|---|
| Hierarchy and identity | Workspace → Tab → split tree → Pane → optional Terminal; switching or moving a view preserves the existing terminal/run identity |
| Tabs | Preview tab contents with arrows or `h`/`l`, Enter to focus, `[`/`]` to move the highlighted tab one position, `n` to open, `r` to rename, `x` to close, and Esc to exit tab mode. Desktop also supports dragging a tab title to either side of another tab |
| Panes | Browse the layout with arrows or `h`/`j`/`k`/`l`, Enter to focus, `r`/`d` to split, `x` to close the highlighted pane, and Esc to cancel |
| Focus and input | Selection targets an exact pane in one client; writer ownership, route fencing, and literal terminal input follow the same contract |
| Names | Rename sets the current tab's name. Each pane follows its terminal title, and an unnamed tab with one pane follows that pane's title |
| Session lifetime | Hiding a tab, closing a presentation window, or detaching is distinct from explicitly closing a terminal; daemon-owned sessions survive client loss |
| Capabilities and limits | Unsupported operations and resource limits are explicit; temporary platform gaps do not define a second set of workspace semantics |
| Runtime exits | Clean exits (`0`, no signal) auto-close the pane and focus the next live pane in the workspace; non-zero or signal exits hold final output read-only with an exit status until explicitly closed |

Share layout transitions and their validation through `corvid-core` and the
daemon; keep rendering, mouse interaction, and key bindings in the presentations.
Equivalent action sequences must produce equivalent domain state and lifecycle
outcomes.

Both clients can create tabs and split or select panes on the daemon. A pane
writer can close views in its workspace when the target contains no pane
owned by another writer. The daemon removes the
target and stops its PTYs. Removing the last pane removes its tab, and removing
the last tab removes its workspace. When the active pane closes, the daemon
prefers an available live pane in the same tab. It then searches nearby tabs
in the same workspace, using the order before removal and preferring the
right tab at equal distance. Closing a background tab preserves focus.
If none is available, the client detaches.
Closing the final workspace leaves a fresh layout without a running shell.
Closing the GUI window releases its writer lease while the daemon keeps its PTYs
alive. Operation-by-operation parity remains subject to A32.

Runtime child exits share the same lifecycle across daemon-managed views
(including Command Palette agent launches and custom `CreateView.launch` targets)
and Desktop Direct Mode:

- **Clean exits (`exit 0`, no signal)**: When a foreground or background child
  process exits cleanly, the runtime automatically closes its pane using the
  same tab/workspace collapse and destination-selection rules above. An attached
  active client seamlessly switches via `ViewChanged` to the nearest available
  live pane without disconnecting; only closing the last available pane detaches
  the client (`TerminalExited`).
- **Abnormal exits (non-zero status or signal)**: The pane stays open in a
  read-only held state with its final output, scrollback/history, and
  formatted exit status (`Exited (N)` / signal) so errors remain inspectable.
  Switching away to another tab and back stays connected without forcing a
  reattach, and Hub/Agent Deck live state retires immediately
  (`TerminalState.exit_status` populated, `ProjectedTerminal.is_live = false`).
  Explicitly closing a held-exited pane, tab, or workspace requires one gesture
  without a confirmation prompt in Desktop (the held-exited bar's `Close`
  button or view close controls) and works via `Ctrl+] p x` or close commands
  in TUI.
- **Daemon shutdown vs. runtime exit**: Stopping or upgrading the daemon
  tears down its child processes without treating them as clean runtime exits,
  preserving saved workspace, tab, and pane layouts for explicit restoration.

Tab reordering updates the daemon's persisted layout and is published through the
existing workspace watch. Both gestures keep the same tab, pane, terminal, and
input-route identities. Each move applies immediately, and leaving tab mode ends
the preview. Desktop negotiates `reorder_tab.v1` on the interactive connection.

## Error Formatting and Presentation Boundaries

Shared crates (`corvid-protocol`, `corvid-client`, `corvid-daemon`, and
daemon-bootstrap APIs re-exported by `corvid-tui`) must emit structured errors
or presentation-neutral `ProtocolFault` messages without embedding CLI commands,
flags, or TUI-only instructions. Keep wire `ProtocolFault.code` values unchanged
for compatibility.

- Render CLI/TUI command hints exclusively in `corvid-tui`'s top-level CLI
  formatter (`format_cli_error`), except for hidden Desktop helper subcommands
  such as `desktop-handoff`.
- Format all user-visible Desktop errors, banners, toasts, and prompts through
  `crates/corvid-desktop/src/error_format.rs` (`format_desktop_error`,
  `format_protocol_fault`, and `sanitize_desktop_message`), translating faults
  into GUI-appropriate actions and defensively rewriting legacy messages from
  older daemons.
