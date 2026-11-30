- Propagate the user's interactive/login shell environment (`PATH` and exported variables) and UTF-8 locale alignment to managed Unix agent launches and provider version probes, fixing missing runtime tools (such as `nvm`-managed `node`) in agent hooks. [#594](https://github.com/DosangGu/corvid/pull/594)
- Allow unnamed agent tabs launched via `Ctrl+]` to follow automatic terminal OSC title updates instead of locking the tab name to the provider label. [#595](https://github.com/DosangGu/corvid/pull/595)

[Distribution guide](https://github.com/DosangGu/corvid/blob/v0.11.2/docs/guides/release-and-install.md) · [Full changelog](https://github.com/DosangGu/corvid/compare/v0.11.1...v0.11.2)
