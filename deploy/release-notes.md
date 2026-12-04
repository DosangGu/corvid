- Unify Desktop `Ctrl+]` command popovers under a single **Commands** button. [#682](https://github.com/DosangGu/corvid/pull/682)
- Add an extensible `ProviderId`/`ProviderDescriptor` schema, declarative `ProviderRegistry`, and OSC `provider_id` propagation across daemon and Agent Deck. [#672](https://github.com/DosangGu/corvid/pull/672) [#673](https://github.com/DosangGu/corvid/pull/673)
- Introduce `corvid-hub` with multi-host observation, event-diffing, single-local Event Bus and safe-action IPC, and Agent Deck projection/client integration. [#674](https://github.com/DosangGu/corvid/pull/674) [#675](https://github.com/DosangGu/corvid/pull/675) [#676](https://github.com/DosangGu/corvid/pull/676)
- Deliver event-driven program status transitions via `VtEvent` and consolidate SGR and Ghostty prompt parsing into a single `vte::Parser` pass. [#670](https://github.com/DosangGu/corvid/pull/670) [#681](https://github.com/DosangGu/corvid/pull/681)
- Restore Unix `PATH` fallback and shell environment propagation for agent launches in the daemon. [#683](https://github.com/DosangGu/corvid/pull/683)

[Distribution guide](https://github.com/DosangGu/corvid/blob/v0.13.0/docs/guides/release-and-install.md) · [Full changelog](https://github.com/DosangGu/corvid/compare/v0.12.5...v0.13.0)
