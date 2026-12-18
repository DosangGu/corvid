# corvid-ghostty-vt-sys

Raw FFI bindings for official `libghostty-vt` releases used inside the Corvid
workspace.

- Pinned release metadata and SHA-256 checksums live in `GHOSTTY.lock`.
- Prebuilt archives are linked on macOS (XCFramework) and Windows GNU targets;
  other targets build the pinned official source tarball with Zig 0.17.
- Refresh `GHOSTTY.lock` with `python3 deploy/sync_libghostty.py vt-X.Y.Z` and
  regenerate `src/bindings.rs` with the standalone `tools/ghostty-bindgen` tool.

Adapted from `ghostty-vt-sys` 0.9.0 (Apache-2.0) and `libghostty-vt-sys` 0.2.2
(MIT OR Apache-2.0). See `LICENSE` and `LICENSE-GHOSTTY`.
