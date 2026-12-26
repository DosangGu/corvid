#!/usr/bin/env python3
"""Unit tests for deploy/crates_io.py local-overlay cache cleanup."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import crates_io


class CratesIoCacheTests(unittest.TestCase):
    def test_clear_packaged_crate_cache_removes_only_matching_overlay_entries(self):
        with TemporaryDirectory() as tmp:
            cargo_home = Path(tmp)
            overlay_src = cargo_home / "registry" / "src" / "-78890b46b741605b"
            overlay_cache = cargo_home / "registry" / "cache" / "-78890b46b741605b"
            remote_src = cargo_home / "registry" / "src" / "index.crates.io-1949cf8c6b5b557f"
            remote_cache = cargo_home / "registry" / "cache" / "index.crates.io-1949cf8c6b5b557f"

            stale_src = overlay_src / "corvid-protocol-0.23.2"
            stale_src.mkdir(parents=True)
            (stale_src / "Cargo.toml").write_text("")

            other_version_src = overlay_src / "corvid-protocol-0.23.1"
            other_version_src.mkdir(parents=True)
            other_crate_src = overlay_src / "serde-1.0.0"
            other_crate_src.mkdir(parents=True)

            overlay_cache.mkdir(parents=True)
            stale_archive = overlay_cache / "corvid-protocol-0.23.2.crate"
            stale_archive.write_bytes(b"stale")
            other_version_archive = overlay_cache / "corvid-protocol-0.23.1.crate"
            other_version_archive.write_bytes(b"old")
            other_crate_archive = overlay_cache / "serde-1.0.0.crate"
            other_crate_archive.write_bytes(b"dep")

            preserved_remote_src = remote_src / "corvid-protocol-0.23.2"
            preserved_remote_src.mkdir(parents=True)
            remote_cache.mkdir(parents=True)
            preserved_remote_archive = remote_cache / "corvid-protocol-0.23.2.crate"
            preserved_remote_archive.write_bytes(b"remote")

            with patch.dict("os.environ", {"CARGO_HOME": str(cargo_home)}):
                crates_io.clear_packaged_crate_cache(["corvid-protocol"], "0.23.2")

            self.assertFalse(stale_src.exists())
            self.assertFalse(stale_archive.exists())
            self.assertTrue(other_version_src.exists())
            self.assertTrue(other_crate_src.exists())
            self.assertTrue(other_version_archive.exists())
            self.assertTrue(other_crate_archive.exists())
            self.assertTrue(preserved_remote_src.exists())
            self.assertTrue(preserved_remote_archive.exists())

    def test_clear_packaged_crate_cache_noop_when_registry_missing(self):
        with TemporaryDirectory() as tmp:
            with patch.dict("os.environ", {"CARGO_HOME": tmp}):
                crates_io.clear_packaged_crate_cache(["corvid-protocol"], "0.23.2")

    def test_cargo_home_defaults_to_home_dot_cargo_when_unset_or_empty(self):
        with patch.dict("os.environ", {"CARGO_HOME": ""}):
            self.assertEqual(crates_io.cargo_home(), Path.home() / ".cargo")

    def test_find_package_warnings_filters_to_workspace_crates(self):
        output = "\n".join(
            [
                "\x1b[33mwarning\x1b[0m: `corvid-protocol` (lib) generated 4 warnings",
                "warning: `corvid-protocol` (manifest) generated 1 warning",
                "warning: `third-party-crate` (lib) generated 2 warnings",
                "warning: `corvid-tui` (bin \"corvid\") generated 0 warnings",
            ]
        )
        self.assertEqual(
            crates_io.find_package_warnings(output, ["corvid-protocol", "corvid-tui"]),
            [
                "warning: `corvid-protocol` (lib) generated 4 warnings",
                "warning: `corvid-protocol` (manifest) generated 1 warning",
            ],
        )

    def test_find_package_warnings_clean_output(self):
        output = "   Compiling corvid-protocol v0.23.3\n    Finished `dev` profile\n"
        self.assertEqual(
            crates_io.find_package_warnings(output, ["corvid-protocol"]),
            [],
        )


if __name__ == "__main__":
    unittest.main()
