- Simplify the plugin permission and trust model by decoupling capabilities (`companion_panes` and remote headless UI guards) from `PluginTrust`, making `"trust"` optional/derived, and inferring structural permissions from manifest declarations—fixing remote SSH/WSL installation and auto-opening of `corvid.code-guide` / Code Reader. [#1128](https://github.com/DosangGu/corvid/pull/1128)
- Prune older managed `daemon-bin/<semver>` versions best-effort after successful daemon upgrades on Unix and Windows. [#1129](https://github.com/DosangGu/corvid/pull/1129)

[Distribution guide](https://github.com/DosangGu/corvid/blob/v0.24.5/docs/guides/release-and-install.md) · [Full changelog](https://github.com/DosangGu/corvid/compare/v0.24.4...v0.24.5)
