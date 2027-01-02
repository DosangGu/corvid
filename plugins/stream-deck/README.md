# Corvid Stream Deck Plugin

Elgato Stream Deck (Windows/macOS) and OpenDeck (Linux) integration for Corvid AI coding agents.

## Actions

- **Agent Slot**: Shows a prioritized AI agent card (144×144 dynamic SVG). Short press focuses the exact terminal; 500 ms long press toggles Pin/Unpin or acknowledges an unseen alert.
- **Queue / Page**: Displays overflow count (`+N`) and waiting badge; short press cycles pages, long press returns to page 1.
- **Focus Next Waiting**: Focuses the highest-priority waiting or attention agent (with optional `hostFilter` and `includeResponses`).
- **Hosts Status**: Summarizes ready, connecting, and offline Corvid hosts.

## Prerequisites

- **Corvid Desktop >= 0.26.0** (provides `hub.services.v1` on the local Hub IPC socket/named pipe).
- **`corvid.ai-agents`** plugin enabled inside Corvid.

## Install from Release

1. Download `app.corvid.streamdeck-<version>.streamDeckPlugin` from GitHub Releases (tagged `stream-deck-v<version>`).
2. Double-click the archive to install it into Elgato Stream Deck or OpenDeck.
3. Restart Stream Deck if prompted and add actions from the **Corvid** category.

## Local Build & Packaging

Build the release binary for your host platform:

```sh
cargo build --manifest-path plugins/Cargo.toml --locked --release -p corvid-stream-deck
```

Package a `.streamDeckPlugin` archive (one or more platform binaries can be passed):

```sh
python3 deploy/stream_deck_release.py package \
  --windows-binary plugins/target/x86_64-pc-windows-msvc/release/corvid-stream-deck.exe \
  --macos-binary plugins/target/aarch64-apple-darwin/release/corvid-stream-deck \
  --linux-binary plugins/target/x86_64-unknown-linux-musl/release/corvid-stream-deck \
  --output dist
```

## Release Tag Convention

This plugin is hosted by Stream Deck / OpenDeck rather than Corvid's `ExtensionServer`, so it is released separately from Corvid's `registry.json` via `stream-deck-v<semver>` tags (`.github/workflows/stream-deck-release.yml`). Tag pushes sign and notarize the macOS binary before packaging and publishing the immutable GitHub Release (`--latest=false`).
