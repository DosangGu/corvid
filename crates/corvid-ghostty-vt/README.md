# corvid-ghostty-vt

Slim safe Rust wrapper around `corvid-ghostty-vt-sys` exposing the
`libghostty-vt` modules used by `corvid-vt`: terminal state and effects,
render-state projection, snapshots, Kitty graphics (including PNG decoding),
paste safety, and Unicode grapheme width helpers.

Adapted from `ghostty-vt` 0.9.0 (Apache-2.0) and `libghostty-vt` 0.2.2
(MIT OR Apache-2.0). See `LICENSE` and `LICENSE-GHOSTTY`.
