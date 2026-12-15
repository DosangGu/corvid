# Continuous Integration and Validation

## Pull requests

**Checks / Basics** runs automatically on PRs targeting `main`, `feature/**`,
or `release/**` and verifies whitespace, Rust formatting, Python script syntax
and undefined names (`pyflakes3`), workspace version consistency, shared icons,
package manifests, and installer shell syntax.

PRs targeting `feature/**` run **Checks / Feature**, which detects changed
components and runs the matching Linux and native (`macos-latest`,
`windows-latest`) checks in a unified workflow, alongside **Checks / Advisories**
when dependency manifests change.

PRs targeting `main` (from any branch, including single-PR tasks and final
`feature/<name>` → `main` PRs) or `release/**` run full release qualification
(**Checks / Release**) for all non-documentation changes,
alongside **Checks / Advisories** when dependency manifests change. A
documentation-only PR to `main` or `release/**` runs **Checks / Basics**.

| Workflow | Scope on a matching PR |
| --- | --- |
| **Checks / Basics** (`main`, `feature/**`, `release/**` PRs) | Whitespace, Rust formatting, Python syntax/`pyflakes3`, workspace version consistency, shared icons, manifest and packaging fixtures, and installer shell syntax. |
| **Checks / Feature** (`feature/**` PRs) | Path-filtered Linux and native (`macos-latest`, `windows-latest`) checks across Core/daemon (`corvid-async`, `corvid-core`, `corvid-protocol`, `corvid-vt`, `corvid-daemon`, `corvid-update`, Compio-only protocol build, Tokio dependency graph), TUI (`corvid-client`, `corvid-tui` integration and `interactive.py --tty-only`), Desktop (unit/IPC fixtures, `desktop_symbols`, standalone daemon attach, macOS/Windows native font checks (`windows_text`), macOS `control`, Windows `windows_daemon` and `terminal::session::direct` ConPTY), Agent Deck (`corvid-agent-deck-ui` including `--features ui-tests` clippy, `corvid-ai-agents`), and Plugin Platform (`corvid-hub`, `corvid-extension-host`, `corvid-plugin-sdk`, `corvid-sandbox`). |
| **Checks / UI** (manual dispatch) | On-demand Desktop and Agent Deck UI tests (`smoke`, `desktop-lifecycle`, `desktop-direct`, Windows x64 `deck-focus`/`deck-tray`/`deck-ui`, or a selected case) by platform. |
| **Checks / Advisories** (`main`, `feature/**`, `release/**` PRs) | RustSec vulnerability audit (`cargo-deny`) when `Cargo.toml`, `Cargo.lock`, or `deny.toml` changes (also runs daily on `main`). |
| **Checks / Release** (`main`, `release/**` non-doc PRs) | Full five-target release builds, runtime/workspace tests and Clippy (including `corvid-agent-deck-ui --features ui-tests`), cross-platform Desktop UI suites (`desktop-lifecycle` and `desktop-direct` on Linux x64/ARM64, Windows x64, and macOS) reusing the built release binaries, Linux SSH/Agent Deck UI suites, Windows x64 Agent Deck UI suites (`deck-focus`, `deck-tray`, `deck-ui`), five-target packaged UI smoke tests, macOS DMG/Dock tests, Windows Setup tests, Alpine WSL 2 probe and Desktop/daemon upgrade lifecycle test on Windows x64, and Cargo source package verification. |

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

### Hosted macOS runner cancellations

If GitHub cancels a `macos-latest` job before assigning a runner, check the
job annotation for limited Apple Silicon capacity. **Retry macOS runner
assignment** retries one confirmed pre-assignment cancellation in a first
attempt of **Checks / Feature**, **Checks / UI**, **Checks / Release**, or
**Publish Corvid Release** from this repository. If multiple jobs lost their
runner or the retry also loses its runner, use the job links to select which work to resume. Once the
workflow attempt has completed, set `JOB_ID` to the number at the end of the
job URL and rerun that job. GitHub retains the completed matrix results and
reruns jobs that depend on the selected job. [GitHub Actions rerun documentation](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs)

```sh
gh run rerun --repo DosangGu/corvid --job "$JOB_ID"
```

Record the job link, runner label, and queue duration in [issue #399](https://github.com/DosangGu/corvid/issues/399).

## Release qualification

**Checks / Release** runs automatically on all non-documentation PRs targeting
`main` or `release/**`, on `main` pushes that update lockfile, toolchain, or
build configuration (skipped when `deploy/release-notes.md` changes to avoid
overlapping with an immediate release tag push), on manual dispatch, and via
**Publish Corvid Release** when pushing a `v*` tag. It builds and tests release
packages for Linux and Windows x64 and ARM64 and for Apple Silicon macOS, runs
all runtime, workspace, Clippy, Linux SSH, and Desktop/Agent Deck UI suites, and
verifies Cargo source packages on Linux, Windows, and macOS.

The workflows use `ubuntu-latest`, `windows-latest`, and `macos-latest` for the
default images. Linux and Windows ARM64 use `ubuntu-26.04-arm` and
`windows-11-arm`. Release publication builds the assets from the tag with
the same targets. Each installer job must pass the packaged UI smoke suite
before GitHub Release publication. See [build and publish](../guides/release-and-install.md#build-and-publish).

| Platform | Automated behavior |
| --- | --- |
| All five targets | Runtime and workspace Rust tests, Clippy, and native builds. Tests cover protocol framing, identities, input fencing, and restoration through the daemon/client boundary. |
| Windows | `windows_daemon.rs` runs real ConPTY sessions and private named pipes, including input/paste isolation, tab naming, detach/resume, multiple writers, provider observations, and daemon handoff. Daemon and client tests cover PowerShell history and delivery of queued events after pipe closure. |
| Windows and macOS | The runtime jobs verify the Compio-only protocol build and check the native workspace dependency graph for Tokio. The macOS runtime tests exercise agent recovery with a delayed Claude confirmation. |
| Linux and macOS | `interactive.py --tty-only` exercises real PTYs: fragmented UTF-8, escape sequences, bracketed paste, terminal queries, resize, Ctrl-C, exit status, TTY restoration, pairing, tabs, and reattachment to the same child. Linux runs the full interactive suite instead of the TTY-only subset. |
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
python3 crates/corvid-tui/tests/interactive.py --tty-only target/debug/corvid
```

On Linux, run `interactive.py` without `--tty-only` for the additional process
and provider cases. `ssh_lifecycle.py target/debug/corvid` also needs `sshd`,
`ssh-keygen`, `protoc`, `tic`, and a working `systemctl --user` session. The CI job
starts the runner's user manager before invoking that fixture.

### Desktop and Agent Deck UI

Core Desktop UI scenarios and drivers live in `tests/ui/linux/`,
`tests/ui/macos/`, and `tests/ui/windows/`, with shared harness helpers in
`tests/ui/harness.py` and `tests/ui/scenario.py`. The platform directories also
contain the Linux SSH and the macOS Dock and DMG scenarios. Agent Deck plugin
UI tests, drivers, and fixtures live separately under
`plugins/agent-deck/tests/ui/` (including `linux_deck.rs` and
`windows_tray.rs`). The TUI PTY suite lives alongside the other integration
tests in `crates/corvid-tui/tests/`.

Build the executables and run either suite from the checkout. Use `python3`
where the platform installs Python under that name.

```sh
cargo build --locked -p corvid-tui -p corvid-desktop -p corvid-agent-deck-ui
python tests/ui/run.py --list
python tests/ui/run.py --build target/debug --suite smoke
python tests/ui/run.py --build target/debug --case desktop-paste
python tests/ui/run.py --assets target/dist --suite smoke

python plugins/agent-deck/tests/ui/run.py --list
python plugins/agent-deck/tests/ui/run.py --build target/debug --suite smoke
python plugins/agent-deck/tests/ui/run.py --assets target/dist --suite smoke
```

`--assets` takes a release asset directory containing the Linux Desktop archive,
Windows Desktop ZIP, or macOS DMG for the current platform. `--suite full`
includes Linux window and Deck focus tests for a build, the Windows Deck tray
test, and the macOS Deck focus and DMG verification cases. The DMG verification
requires a DMG. The Windows tray case compiles the Rust integration test and
uses the selected Deck executable.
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
  GUI session for these tests.

In GitHub Actions, run **Checks / UI** to select a platform and optional case.
Failures report the scenario in the job log and save available screenshots and
process logs under `target/ui-tests/`.

### SSH title synchronization

To run the Linux Desktop title test over isolated loopback SSH, install OpenSSH
client/server and ensure `/run/sshd` exists, then run:

```sh
cargo build --locked -p corvid-tui
python3 tests/ui/linux/test_title_ssh.py --binary target/debug/corvid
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
python deploy/test_wsl.py --rootfs rootfs.tar.gz --desktop-test corvid_desktop_test.exe --daemon corvidd
```

Build the Windows test executable with `cargo test --locked --release -p corvid-desktop
--bin corvid-desktop --no-run`. Supply a release-build Linux musl daemon for
the distribution architecture with libghostty-vt. The harness verifies
managed install consent, then opens a PTY and checks that the shell survives a
daemon upgrade. It unregisters the temporary distribution it imported.

## Intermittent CI Failures

When you find an intermittent CI workflow failure, open a GitHub issue to track it.
If an issue already tracks the failure, add a comment linking to the failed workflow run.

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
