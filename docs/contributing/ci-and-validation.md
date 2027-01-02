# Continuous Integration and Validation

## Pull requests

**Checks / Basics** runs automatically on PRs targeting `main`, `feature/**`,
or `release/**` and verifies whitespace, Rust formatting, Python script syntax
and undefined names (`pyflakes3`), Markdown relative links
(`tools/check_doc_links.py`), workspace version consistency, shared icons,
package manifests, and installer shell syntax.

PRs targeting `feature/**` run **Checks / Feature** when changed files match its
explicit `paths` allowlist, detecting changed components and running the
matching Linux and native (`macos-latest`, `windows-latest`) checks in a unified
workflow, alongside **Checks / Advisories** when dependency manifests change.

PRs targeting `main` (from any branch, including single-PR tasks and final
`feature/<name>` → `main` PRs) or `release/**` run full release qualification
(**Checks / Release**) when changed files match its explicit `paths` allowlist,
alongside **Checks / Advisories** when dependency manifests change. PRs that
only touch docs, tools, or unrelated maintenance workflows run **Checks /
Basics**.

GitHub Actions workflows must use explicit `paths` allowlists instead of
`paths-ignore` so newly added directories or maintenance files do not
inadvertently trigger heavy CI runs. **Checks / Basics** rejects any
`paths-ignore:` key in `.github/workflows/*.yml`.

| Workflow | Scope on a matching PR |
| --- | --- |
| **Checks / Basics** (`main`, `feature/**`, `release/**` PRs) | Whitespace, Rust formatting, Python syntax/`pyflakes3`, Markdown relative links (`tools/check_doc_links.py`), workspace version consistency, shared icons, manifest and packaging fixtures, and installer shell syntax. |
| **Checks / Feature** (`feature/**` PRs) | Path-filtered Linux and native (`macos-latest`, `windows-latest`) checks including `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` on Linux across Core/daemon (`corvid-async`, `corvid-core`, `corvid-protocol`, `corvid-vt`, `corvid-daemon`, `corvid-update`, minimal protocol build (`--no-default-features`)), TUI (`corvid-client`, `corvid-tui` integration and `pty_interactive.py --tty-only`), Desktop (unit/IPC fixtures, `desktop_symbols`, standalone daemon attach, macOS/Windows native font checks (`windows_text`), macOS `control`, Windows `windows_daemon` and `terminal::session::direct` ConPTY), Plugin Platform (`corvid-hub`, `corvid-extension-host`, `corvid-plugin-sdk`, `corvid-sandbox`, `corvid-wasm-abi`, `corvid-wasm-host`), and automatic per-OS platform suites when `tests/platform/**` changes (also manually dispatchable via `workflow_dispatch` with `platform`/`suite`/`case`). |
| **Checks / Plugins** (`main`, `feature/**`, `release/**` PRs and `main` pushes) | Plugin workspace (`plugins/Cargo.toml`) formatting, Clippy, `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` (Linux), tests, release/Stream Deck script tests, and `cargo-deny` checks across Linux, macOS, and Windows. |
| **Checks / Advisories** (`main`, `feature/**`, `release/**` PRs) | RustSec vulnerability audit, license allowlist, crate source restrictions, and crate bans (`cargo-deny`) when dependency manifests, `Cargo.lock`, or `deny.toml` change (also runs daily on `main`). |
| **Checks / Release** (`main`, `release/**` allowlisted PRs) | Full five-target release builds, runtime/workspace tests, Clippy, Linux `ubuntu-latest` workspace `rustdoc` (`-D warnings`), cross-platform Desktop platform suites (`desktop-lifecycle` and `desktop-direct` on Linux x64/ARM64, Windows x64, and macOS) reusing the built release binaries, Linux SSH platform suites, five-target packaged platform smoke tests, macOS DMG/Dock tests, Windows Setup tests, Alpine WSL 2 probe and Desktop/daemon upgrade lifecycle test on Windows x64, and Cargo source package verification. |

Workspace manifest, lockfile, and Rust toolchain changes trigger the matching
workflows for the target branch. Basics runs on every PR to `main`,
`feature/**`, and `release/**` and has a stable job name (`PR basics`) required
by branch rulesets. Workflows with `workflow_dispatch` can be launched manually
after they are available on `main`, including on `feature/*` or stacked
branches.

GitHub's native stack feature evaluates workflow branch filters against the
stack's trunk for every entry. To run CI only as each PR reaches `main`,
keep each PR based on the preceding branch and retarget it after that PR merges.
See [GitHub's stack CI documentation](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/optimizing-ci-for-stacked-pull-requests).

`DosangGu/corvid` configures GitHub Actions' fork PR approval policy to
`all_external_contributors`, so external contributor PR workflows wait for
maintainer approval after Stage 1 source and security review. See
[External Contributor PR Review and Prompt-Injection Defense](workflow-and-prs.md#external-contributor-pr-review-and-prompt-injection-defense).

### Hosted macOS runner cancellations

If GitHub cancels a `macos-latest` job before assigning a runner, check the
job annotation for limited Apple Silicon capacity. **Retry macOS runner
assignment** retries one confirmed pre-assignment cancellation in a first
attempt of **Checks / Feature**, **Checks / Release**,
**Checks / macOS Signing**, or **Publish Corvid Release** from this
repository. If multiple jobs lost their
runner or the retry also loses its runner, use the job links to select which work to resume. Once the
workflow attempt has completed, set `JOB_ID` to the number at the end of the
job URL and rerun that job. GitHub retains the completed matrix results and
reruns jobs that depend on the selected job. [GitHub Actions rerun documentation](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs)

```sh
gh run rerun --repo DosangGu/corvid --job "$JOB_ID"
```

Record the job link, runner label, and queue duration in [issue #399](https://github.com/DosangGu/corvid/issues/399).

For persistent hosted capacity outages, setting the repository variable
`MACOS_SELF_HOSTED_ENABLED=true` routes internal (non-fork) macOS jobs in
**Checks / Release** and **Checks / Feature** to an on-demand
ephemeral self-hosted runner labeled
`["self-hosted", "macOS", "ARM64", "corvid-macos-ondemand"]` (including when
rerunning a failed job). When unset or `false` (the default), and always on
external fork PRs (`head.repo.fork == true` or
`head.repo.full_name != github.repository`), macOS jobs continue using
GitHub-hosted `macos-latest`.

#### Self-hosted macOS runner isolation and privacy

- **Window-only screenshots**: macOS UI and DMG tests must capture only target
  application windows via `screencapture -x -l <window_id>`
  (`target/desktop-macos.png`, `target/agent-deck-macos.png`, and failure
  captures). Do not use full-display captures (`screencapture -D` or omitting
  `-l`), because uploaded CI preview and failure artifacts are public and jobs
  may execute on a personal self-hosted Mac.
- **Minimal host diagnostics**: assertion failures should report only
  fixture/`Corvid` matches and aggregate counts rather than dumping unrelated
  host state (such as all pinned user Dock items).
- **Host environment isolation**: macOS platform tests must tolerate
  pre-existing `/Applications/Corvid.app` installs, pinned `Corvid` Dock tiles,
  and non-ASCII input sources (for example Korean 2-Set IME, switching and
  restoring via `ascii_input_source()`), and must target Desktop and Agent
  Deck processes by exact fixture executable path.

## Release qualification

**Checks / Release** runs automatically on PRs targeting `main` or `release/**`
whose changes match its explicit `paths` allowlist, on `main` pushes that update
lockfile, toolchain, or build configuration (skipped when `deploy/release-notes.md`
changes to avoid overlapping with an immediate release tag push), on manual
dispatch, and via **Publish Corvid Release** when pushing a `v*` tag. It builds
and tests release packages for Linux and Windows x64 and ARM64 and for Apple
Silicon macOS, runs all runtime, workspace, Clippy, Linux SSH, and Desktop/Agent
Deck UI suites, and verifies Cargo source packages on Linux, Windows, and macOS.

The workflows use `ubuntu-latest`, `windows-latest`, and `macos-latest` for the
default images. Linux and Windows ARM64 use `ubuntu-26.04-arm` and
`windows-11-arm`. **Checks / Release** uses `package.yml` for unsigned
qualification (ad-hoc macOS signing, with no skipped signing jobs). Release
publication builds the assets from the tag with the same targets via
`package-signed.yml`, which signs, notarizes, and staples macOS artifacts
through the `macos-signing` GitHub Environment (using an ephemeral keychain
restored and removed on `always()`). To dry-run signing and notarization on
demand before tagging, dispatch **Checks / macOS Signing**
(`checks-macos-signing.yml`). Each installer job must pass the packaged UI
smoke suite before GitHub Release publication. See
[build and publish](../guides/release-and-install.md#build-and-publish).

| Platform | Automated behavior |
| --- | --- |
| All five targets | Runtime and workspace Rust tests, Clippy, and native builds. Tests cover protocol framing, identities, input fencing, and restoration through the daemon/client boundary. |
| Windows | `windows_daemon.rs` runs real ConPTY sessions and private named pipes, including input/paste isolation, tab naming, detach/resume, multiple writers, provider observations, and daemon handoff. Daemon and client tests cover PowerShell history and delivery of queued events after pipe closure. |
| Windows and macOS | The runtime jobs verify the minimal protocol build (`--no-default-features`). The macOS runtime tests exercise agent recovery with a delayed Claude confirmation. |
| Linux and macOS | `pty_interactive.py --tty-only` exercises real PTYs: fragmented UTF-8, escape sequences, bracketed paste, terminal queries, resize, Ctrl-C, exit status, TTY restoration, pairing, tabs, and reattachment to the same child. Linux runs the full interactive suite instead of the TTY-only subset. |
| Linux | The full interactive suite also checks automatic daemon startup, shell continuity across replacement, and synthetic agent notifications. The loopback OpenSSH fixture checks abrupt disconnects, companion resynchronization, and same-PTY reattachment under a transient systemd user service. |
| All five Desktop targets | The packaged UI smoke suite opens Desktop, connects to the fixture daemon, and opens an Agent Deck window. |
| Linux, Windows x64, and macOS Desktop | Linux (`ubuntu-latest`, `ubuntu-26.04-arm`), Windows x64 (`windows-latest`), and macOS (`macos-latest`) run `desktop-lifecycle` and `desktop-direct` UI suites using the built Desktop binaries before installer packaging. Windows x64 also runs Agent Deck `deck-focus`, `deck-tray`, and `deck-ui` (`windows_deck.rs`). The packaged smoke suite pastes synthetic Unicode through the system clipboard and checks the receiving shell; Linux and Windows x64 also check tab isolation. |
| Linux Desktop | Xvfb/Openbox tests drive the real application with keyboard and clipboard events. They check Unicode paste, tab creation and selection, independent windows, the new-window menu, settings, close/quit/relaunch, saved window count, and retained shell variables. |

The Python integration drivers run as explicit workflow steps. UI tests check
observable state and exact synthetic output using a private profile and a
temporary daemon. Linux creates a separate X11 display for each case.
The SSH fixture generates temporary keys and pins its loopback server's host key;
it does not need repository secrets or an external host.

Title regressions exercise a paused consumer, a 256-update burst, a blocked
Desktop render thread, injected delivery delay, subscription recovery, and daemon
epoch rejection. Native PTY tests cover title publication and reattachment without
new output. Linux Desktop additionally runs the title path over real loopback SSH
with hosted PTYs. These tests exercise Desktop's state delivery, not screen paint
latency or a comparison against another terminal multiplexer.

TTY restoration compares every mode, speed, and control character. On macOS,
only the kernel-managed `PENDIN` state bit is excluded: Darwin sets it when
canonical input is restored, independently of the saved configuration.
See [Darwin's terminal attribute handling](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/tty.c).

These checks provide portions of A19 (terminal compatibility), A20 (input
isolation), A21 (disconnect survival), A25 (Desktop recovery), and A32 (shared
workspace actions). They do not establish every acceptance case in those rows.

## Additional packaging checks

Package integration tests installation, corruption rejection, version switching,
and daemon lifecycle on all three platforms. Windows validates executable icons and Setup
install/upgrade/uninstall. macOS validates the DMG, signatures, architectures,
bundled runtimes, and a real Desktop window.

## Reproduce locally

From a checkout in a trusted directory, build the runtime and run the PTY tests:

```sh
cargo build --locked -p corvid-tui -p corvid-daemon
python3 tests/platform/run.py --build target/debug --case tui-pty-tty
```

On Linux, run `tests/platform/linux/run.py --build target/debug --case tui-pty-full`
for the additional process and provider cases. `tui-ssh-lifecycle`
(`tests/platform/linux/test_ssh_lifecycle.py`) also needs `sshd`,
`ssh-keygen`, `protoc`, `tic`, and a working `systemctl --user` session. The CI job
starts the runner's user manager before invoking that fixture.

### Platform tests (Desktop, Agent Deck, and OS integration)

Platform-dependent scenarios, drivers, and OS integration suites live by target
OS in `tests/platform/linux/`, `tests/platform/macos/`, and
`tests/platform/windows/`, with shared helpers in `tests/platform/common/`
(`harness.py`, `scenario.py`, `registry.py`, `pty_interactive.py`,
`pty_latency.py`, `test_install.py`). Agent Deck plugin platform tests,
drivers, and fixtures live separately under `plugins/agent-deck/tests/platform/`
(including `linux/linux_deck.rs`, `windows/windows_deck.rs`, and
`windows/windows_tray.rs`).

Build the executables and run the current platform's tests from the checkout
(or invoke `tests/platform/<os>/run.py` directly). Use `python3` where the
platform installs Python under that name.

```sh
cargo build --locked -p corvid-tui -p corvid-desktop -p corvid-agent-deck-ui
python tests/platform/run.py --list
python tests/platform/run.py --build target/debug --suite smoke
python tests/platform/run.py --build target/debug --case desktop-paste
python tests/platform/run.py --build target/debug --suite qualify --scope agent-deck
python tests/platform/run.py --assets target/dist --suite smoke
```

`--assets` takes a release asset directory containing the Linux Desktop archive,
Windows Desktop ZIP, or macOS DMG for the current platform. `--suite full`
includes all cases supported by the selected `--build` or `--assets` input on
that OS (for example Linux window/SSH/Deck focus tests, Windows Deck tray/UI
tests, and macOS Deck focus or DMG verification cases). The DMG verification
requires `--assets`. The Windows tray case compiles the Rust integration test
and uses the selected Deck executable.
Run it in a session with a Windows notification area to verify hiding, reopening,
and pinning the Deck. The hosted ARM64 runner did not expose the Deck tray window.

- Linux needs the Desktop build dependencies plus Xvfb, xauth, X11 utilities,
  xdotool, xclip, Openbox, scrot, and a Vulkan driver such as Mesa. The Deck
  focus case also needs OpenSSH client and server and a writable test home.
- Windows smoke tests verify Desktop on ARM64 and also check tab
  isolation, paste, and opening Desktop-hosted Agent Deck (`deck-window`) on x64.
  Run `--case desktop-paste` and `--case deck-window` on an unlocked
  interactive ARM64 desktop with a US input source for those same input checks.
  The hosted ARM64 runner refused foreground activation during qualification.
- macOS needs a logged-in GUI session, Xcode command line tools, and
  Accessibility permission to post input events. The runner wraps local Desktop
  and Deck builds in temporary signed app bundles for the opt-in
  `--case deck-focus`. Paste tests use the system clipboard and foreground
  window. The Deck focus case clicks cards
  in the compact and expanded Deck with Desktop behind Finder and minimized.
  The driver checks pane selection, the foreground process, window restoration,
  and keyboard input, including with two Desktop processes. Use a dedicated
  GUI session for these tests. Screenshots must capture only target application
  windows with `screencapture -x -l <window_id>`; see
  [Self-hosted macOS runner isolation and privacy](#self-hosted-macos-runner-isolation-and-privacy).

In GitHub Actions, platform tests run automatically on matching PRs via
**Checks / Feature** (`feature/**` branches) and **Checks / Release** (`main` and
`release/**` branches), and can also be triggered on demand via
**Checks / Feature** (`workflow_dispatch` with `platform`, `suite`, and `case`
inputs). Failures report the scenario in the job log and save available
screenshots and process logs under `target/platform-tests/`.

### SSH title synchronization

To run the Linux Desktop title test over isolated loopback SSH, install OpenSSH
client/server and ensure `/run/sshd` exists, then run:

```sh
cargo build --locked -p corvid-tui
python3 tests/platform/linux/test_title_ssh.py --binary target/debug/corvid
```

Pass `--release` and/or `--target <triple>` when using those Cargo build options.
The fixture creates private keys, client configuration, a temporary daemon and a
localhost-only SSH server under a temporary home subdirectory, then removes them.
It does not modify the user's SSH configuration or use an external SSH account.
The test prints input-to-title p50/p95/max latency for 32 changes. WAN latency,
packet loss, and the user's SSH configuration require separate environment checks.


## Remaining device qualification

See [Remaining Device Qualification](../qualification/platforms.md#remaining-device-qualification).

## WSL 2 lifecycle check

**Checks / Release** (via Windows x64 installer qualification) boots an isolated
Alpine distribution on the Windows runner, reusing the already-built Linux musl
`corvidd` daemon and Windows Desktop test executable. The probe logs import,
boot, and cleanup, and retries once with a fresh distribution if the first
attempt fails or times out. If both attempts fail, the PR workflow records a
skipped lifecycle in the summary; manual dispatches of `checks-release.yml`
with `require_wsl: true` fail instead. On a WSL 2 Windows host, the same check
can reuse a trusted Linux rootfs archive and matching built artifacts.

```powershell
python tests/platform/windows/test_wsl.py --rootfs rootfs.tar.gz --desktop-test corvid_desktop_test.exe --daemon corvidd
```

Build the Windows test executable with `cargo test --locked --release -p corvid-desktop
--bin corvid-desktop --no-run`. Supply a release-build Linux musl daemon for
the distribution architecture with libghostty-vt. The harness verifies
managed install consent, then opens a PTY and checks that the shell survives a
daemon upgrade. It unregisters the temporary distribution it imported.

## Intermittent CI Failures

When you find an intermittent CI workflow failure, open a GitHub issue to track it.
If an issue already tracks the failure, add a comment linking to the failed workflow run.

## Code Health (`Checks / Code Health`)

**Checks / Code Health** runs every Monday at 09:00 Asia/Seoul (`0 0 * * 1` UTC)
and supports manual `workflow_dispatch` runs on `ubuntu-latest`. It executes the
same stdlib-only Python collector (`tools/code_health.py`) used locally to
produce deterministic, non-blocking reports without committing generated files to
`main`.

- **Manual inputs**: `mode` (`full` runs `cargo-llvm-cov` under `xvfb-run`;
  `static` skips coverage), `git_window_days` (default `90`),
  `compare_previous` (download the latest successful `main` artifact as the
  delta baseline), and `update_issue` (always enabled on `schedule` runs).
- **Report destinations**:
  - **Step Summary**: compact KPI table, crate matrix, hotspots, complexity
    findings, uncovered functions, and baseline deltas.
  - **Artifact (`code-health-report`, 90-day retention)**: `health.json`
    (`schema_version: 1`), `report.md`, `summary.md`, and `raw/cov_summary.txt`.
    Download locally for agent-assisted analysis or refactoring planning with
    `gh run download <RUN_ID> -n code-health-report -D target/code-health/latest`.
  - **Rolling issue (`Weekly Code Health Report`, label `code-health`)**:
    updates the issue body with the latest summary and a 26-week trend table
    (preserving history after artifacts expire) and posts a weekly comment.

Reproduce locally (outputs stay under `target/code-health/`, keeping
`target/debug` and `target/release` untouched):

```sh
python3 tools/code_health.py --mode static
python3 tools/code_health.py --mode full --baseline target/code-health/health.json
python3 tools/test_code_health.py
```

CI coverage reflects Linux (`ubuntu-latest`) unit and integration tests only;
macOS/Windows `#[cfg]` paths and separate platform UI/PTY/SSH suites under
`tests/platform/` are excluded. Baseline deltas flag OS mismatches so
comparisons stay meaningful within the same platform.

## Dependency updates (Dependabot)

[Dependabot](../../.github/dependabot.yml) checks Cargo dependencies and GitHub Actions
every day (including weekends) at 09:00 Asia/Seoul, with up to five open
version-update PRs per ecosystem. Version updates wait at least 14 days after a
release and become eligible at the next check. This cooldown does not delay
security updates and cannot be configured by vulnerability severity. Protobuf
dependencies (`prost*` and `protox`) are updated together; all other updates,
including patches, receive individual PRs for review.
Dependency PRs run the existing packaging and workspace CI and require review
before manual merging. Dependabot security updates are controlled separately
in the repository's security settings.

## Self-hosted macOS runner

[`tools/corvid-macos-runner`](../../tools/corvid-macos-runner) manages the
on-demand ephemeral self-hosted macOS runner (`MACOS_SELF_HOSTED_ENABLED`).
The default max total TTL remains `60m` (`--ttl`,
`CORVID_RUNNER_DEFAULT_TTL`). You can also enable an optional idle timeout via
`--idle-timeout <dur>` / `--idle <dur>` (`CORVID_RUNNER_DEFAULT_IDLE_TIMEOUT`,
default `0` / disabled), disable idle shutdown with `--no-idle-timeout`,
disable both limits with `--no-limit`, or adjust it live with
`set-idle <dur|0>`. Running or completing a job resets the idle timer, and
whichever limit triggers first drains any active job before stopping. By
default, starting a session also launches `caffeinate -d -i -w <pid>` to
prevent idle display sleep, screen savers, and automatic locking while the
session runs, and stops it cleanly on exit, expiry, or Ctrl+C.

```sh
tools/corvid-macos-runner start                               # default 60m max TTL, idle timeout off
tools/corvid-macos-runner start --ttl 3h --idle-timeout 1h    # 3h max cap, stop after 1h idle
tools/corvid-macos-runner start --ttl 2h --no-caffeinate
tools/corvid-macos-runner start --no-idle-timeout
tools/corvid-macos-runner start --no-limit
tools/corvid-macos-runner extend 30m                          # preserves/extends caffeinate
tools/corvid-macos-runner extend 30m --caffeinate             # or --no-caffeinate
tools/corvid-macos-runner set-ttl 1h --no-caffeinate
tools/corvid-macos-runner set-idle 30m                        # or 0 to disable
tools/corvid-macos-runner caffeinate off                      # on | off | status
tools/corvid-macos-runner status
tools/corvid-macos-runner stop                                # graceful drain (keeps caffeinate until done)
```

`caffeinate -d -i` only keeps an **already-unlocked** display session awake;
macOS does not allow software or CLI tools to unlock a screen that is already
locked, nor to override manual locking or closing a MacBook lid.
