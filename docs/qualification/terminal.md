# Phase 0 Terminal Qualification

The Linux spike runs one child PTY and renders its retained screen in an outer TTY.
Its results select `portable-pty` 0.9.0 and `vt100` 0.18.1 for the bounded initial
terminal profile. The production daemon and attach client will exercise the same
terminal behavior across their process boundary.

## Reproduce

Historical Phase 0 spike checks have been superseded by `tests/platform/common/pty_interactive.py --tty-only` and `crates/corvid-vt` tests.

The integration driver needs Linux PTYs and Python with curses.
The spike takes the child program and its arguments as separate CLI arguments.
Its default program is the user's shell.

## Observed Results

The checks ran on Linux 7.2.14-arch1-1 x86_64 with Rust 1.93.1 and crossterm 0.29.0.
The integration driver used an 80×24 kernel PTY with an xterm-style outer input
profile and resized it to 100×30. A separate tmux 3.8 pane check displayed Korean,
a combining mark, and RGB color.

| A19 area | Evidence |
|---|---|
| Fragmentation and input | Screen tests feed UTF-8 one byte at a time. A child behind a real PTY receives the exact split UTF-8, standalone Esc, Alt sequence, arrow sequence, and bracketed paste bytes. |
| Screen modes and colors | Screen tests check wide continuation cells, combining text, indexed and RGB colors, alternate-screen restore, cursor state, erase, and scroll regions. |
| Resize and redraw | Tests resize the screen to 300×120 and 2×2 and resize the live child PTY to 100×30. A redraw reconstructs a stale outer screen, and the dense 300×120 fixture reconstructs every cell within the frame limit. |
| Queries and terminfo | The child sees `TERM=corvid`, loads the bundled terminfo entry, and receives the expected DA, status, cursor-position, and size replies. Query bytes stay on the inner PTY path. |
| Child exit | Ctrl-C reaches the child through the kernel's line discipline. The child status is propagated and the outer TTY attributes are restored. |

`cargo tree -e features -i vte` confirmed that the std feature is disabled.
The locked VTE parser then uses a fixed 1 KiB OSC buffer. The engine caps cell text
at 22 bytes and the spike retains at most 512 history rows. The scrollback and
oversized control-string tests exercise these limits, including a 1 MiB OSC 52
payload. The retained history cell payload is bounded by 512 × 300 × 32 bytes.
Visible and alternate grids, row storage, allocator capacity, and rendering need
additional memory. Phase 1 will account for those allocations across terminals.

The lockfile licenses were inspected from Cargo metadata. The selected engine,
PTY crate, and crossterm are MIT. The transitive license expressions allow the
MIT or Apache terms with an additional Unicode-3.0 term on `unicode-ident`.
`cargo deny --locked check advisories` passed for this lockfile.

## Profile Limits

The child terminfo entry advertises the selected VT subset. Cursor reports use
absolute screen coordinates. Clipboard and window operations are ignored, and
the spike mirrors the selected legacy input modes. It forwards input in order
to its one PTY. The production client will add route fencing, a bounded paste
transaction, and modal sequence recognition. The spike writes full redraws
synchronously. Production rendering needs an independent bounded queue and must
disconnect a stalled client. Reattach, daemon survival, and resource accounting
across many PTYs are Phase 1 gates.

## libghostty-vt runtime

Issue [#377](https://github.com/DosangGu/corvid/issues/377) tracks the daemon
engine migration. Source builds of `corvidd` link `libghostty-vt` 1.1.0 through the workspace-owned `corvid-ghostty-vt` and `corvid-ghostty-vt-sys` crates (`crates/corvid-ghostty-vt-sys/GHOSTTY.lock`). Use Zig
0.17.1 on `PATH` for targets that build the library from source.

```sh
cargo test --locked -p corvid-daemon --lib terminal::screen
cargo build --locked -p corvid-daemon
target/debug/corvidd daemon
```

Ghostty owns the PTY text, cursor and input modes, query replies, reflow, and
history of every new terminal host. On Unix, terminal hosts supporting
`live_migrate.v1` migrate live during daemon replacement via `SCM_RIGHTS` FD
passing (`pty_fd`, private unlinked `corvid_ghostty_vt::snapshot` file, and Linux
`pidfd`) into `terminal-host-adopt` (`TerminalPty::Adopted`), preserving the
running child process, scrollback, and Kitty graphics images. Because an
adopted non-parent host cannot call `waitpid`, child exit status is reported as
synthetic code `0`, and OSC 133 `TrackedGridRef` command-history anchors reset
across migration while `prompt_phase` is preserved. Legacy/Windows hosts that
cannot migrate keep running their original emulator and report
`TerminalState.host_outdated`, allowing in-place `RestartTerminal` from Desktop
or TUI (`Ctrl-] R`). Corvid copies changed
Ghostty rows into immutable text snapshots and encodes ANSI against the last
frame acknowledged by each client. Corvid handles clipboard consent and
delivery. The TUI forwards the ANSI to its outer terminal. Desktop decodes
the same bounded text frame profile in Rust and can read older daemon frames.
The clients can build without Zig or the Ghostty library.

**Checks / Feature** runs the linked VT fixtures and exercises the standalone
daemon through PTY routing, handoff, and the terminal relay on Linux PRs. Release
qualification runs the linked VT fixtures on
all five targets, the relay on Linux and macOS, and the ConPTY shell history
test on Windows.

### Measuring engine costs

Run `python3 spikes/terminal/benchmark_engines.py` with Zig on `PATH`. The
driver builds a release-mode daemon test binary and emits JSON Lines for each
synthetic Codex and Claude Code workload and session count. The [original
comparison](https://github.com/DosangGu/corvid/pull/388) preserves the vt100
baseline. Each case
runs in a fresh process. Use `--sessions 1 32 64` to extend the idle fleet.

`parse_ms` covers fragmented PTY output and reply handling. The frame timings
include encoding and retaining the next acknowledged snapshot. Each frame
starts from a fresh screen mutation. Divide by `frames_per_kind` to get mean
cost and bytes per full or incremental frame. `exported_history_bytes` is the
current bounded history wire size. Linux reports the idle process RSS delta
after all sessions retain scrollback. Unix CPU time covers the complete child
process and is rounded at the OS clock resolution. These synthetic cases do
not include PTY scheduling, clients, or external agent workloads.

### Idle scrollback compression

On 64-bit Linux (`MADV_DONTNEED`), macOS (`MADV_FREE_REUSABLE` /
`MADV_FREE_REUSE`), and Windows (`DiscardVirtualMemory`), `libghostty-vt`
reclaims physical pages behind compressed cold scrollback while keeping their
virtual mappings. Both the daemon terminal worker/host and Desktop Direct mode
compress cold scrollback after two seconds without terminal output, resize, or
a history read, allowing at most one incremental step every 250 ms while idle
and stopping wakeups until new compressible activity occurs. The owner thread
or task handles parsing, rendering, history, and compression. Unsupported
targets and compression errors leave the normal bounded scrollback in use for
that terminal.

### Kitty graphics qualification and proposed client transport

The linked fixture transmits raw RGBA pixels, inspects the placement geometry,
and observes image replacement, screen changes, and deletion. Retransmitting an
image changes its generation and removes its existing placements. Returning
from the alternate screen restores the primary screen's placements. Consumers
must copy needed pixel data while the engine owns the snapshot and discard
cached textures when the image generation or active route changes.

The production text profile disables image storage. A proposed graphics
capability would carry separately bounded image data and placement changes
alongside ANSI frames. Image application would share the existing route,
render generation, and `FrameApplied` boundary. Reattach and route changes
would resend the visible image set. The first profile would accept direct
pixel transfers only, with file, temporary-file, and shared-memory media
disabled at the engine. Bound storage per terminal and bound both the pixel
count and bytes before decoding or forwarding.

GPUI would layer textures over the text grid using the engine-provided source
rectangle, cell placement, and draw layer. TUI would advertise the capability
only after a successful probe of its outer terminal. It would emit newly
encoded Kitty direct transfers with route-local IDs and delete only its own
placements. Clients without the capability keep the existing ANSI text
profile. These client paths and their wire format are proposals.
