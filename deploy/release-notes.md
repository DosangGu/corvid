- Share `PluginSnapshot` on `DesktopWindows` so dynamic plugin commands (such as `AI Agents: Launch Claude Code`, `Launch Codex`, and `Launch Antigravity`) are no longer missed in the initial Desktop window's Command Palette during startup, and avoid UI-thread actor IPC and disk discovery during renders. [#1090](https://github.com/DosangGu/corvid/pull/1090)
- Add an optional idle timeout and live `SIGUSR1` timer updates to `corvid-macos-runner`. [#1089](https://github.com/DosangGu/corvid/pull/1089)

[Distribution guide](https://github.com/DosangGu/corvid/blob/v0.23.4/docs/guides/release-and-install.md) · [Full changelog](https://github.com/DosangGu/corvid/compare/v0.23.3...v0.23.4)
