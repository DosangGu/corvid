#!/usr/bin/env python3
"""Unit tests for deploy/stream_deck_release.py."""
from pathlib import Path
import stat
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
import zipfile

import stream_deck_release as sdr


class StreamDeckReleaseTests(unittest.TestCase):
    def test_parse_tag_accepts_stream_deck_tags_and_rejects_others(self):
        self.assertEqual(sdr.parse_tag("stream-deck-v0.1.0"), "0.1.0")
        self.assertEqual(sdr.parse_tag("stream-deck-v1.2.3-rc.1"), "1.2.3-rc.1")
        for bad in (
            "v0.26.0",
            "plugin-stream-deck-v0.1.0",
            "stream-deck-0.1.0",
            "stream-deck-v0.1",
        ):
            with self.subTest(tag=bad):
                with self.assertRaises(ValueError):
                    sdr.parse_tag(bad)

    def test_validate_accepts_repo_bundle_and_rejects_tag_mismatch(self):
        version, manifest = sdr.validate()
        self.assertEqual(manifest["UUID"], sdr.BUNDLE_UUID)
        self.assertEqual(manifest["CodePathLin"], "bin/corvid-stream-deck-linux")
        sdr.validate(f"stream-deck-v{version}")
        with self.assertRaises(ValueError):
            sdr.validate("stream-deck-v9.9.9")

    def test_package_builds_deterministic_archive_with_unix_modes(self):
        version, manifest = sdr.validate()
        prefix = f"{sdr.BUNDLE_UUID}.sdPlugin"
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            win_bin = root / "corvid-stream-deck.exe"
            mac_bin = root / "corvid-stream-deck-mac"
            lin_bin = root / "corvid-stream-deck-linux"
            win_bin.write_bytes(b"MZ-windows")
            mac_bin.write_bytes(b"MACHO-arm64")
            lin_bin.write_bytes(b"ELF-musl")

            out_a = root / "out_a"
            out_b = root / "out_b"
            for out_dir in (out_a, out_b):
                sdr.package(SimpleNamespace(
                    tag=f"stream-deck-v{version}",
                    windows_binary=win_bin,
                    macos_binary=mac_bin,
                    linux_binary=lin_bin,
                    output=out_dir,
                ))

            asset_name = f"{sdr.BUNDLE_UUID}-{version}.streamDeckPlugin"
            archive_a = out_a / asset_name
            archive_b = out_b / asset_name
            self.assertEqual(archive_a.read_bytes(), archive_b.read_bytes())

            checksum_line = (out_a / f"{asset_name}.sha256").read_text(encoding="utf-8").strip()
            self.assertEqual(checksum_line, f"{sdr.digest_file(archive_a)}  {asset_name}")

            with zipfile.ZipFile(archive_a) as zf:
                names = set(zf.namelist())
                for expected in (
                    f"{prefix}/manifest.json",
                    f"{prefix}/LICENSE",
                    f"{prefix}/imgs/plugin.svg",
                    f"{prefix}/imgs/agent-slot.svg",
                    f"{prefix}/ui/agent-slot.html",
                    f"{prefix}/{manifest['CodePathWin']}",
                    f"{prefix}/{manifest['CodePathMac']}",
                    f"{prefix}/{manifest['CodePathLin']}",
                ):
                    self.assertIn(expected, names)

                for bin_field in ("CodePathWin", "CodePathMac", "CodePathLin"):
                    info = zf.getinfo(f"{prefix}/{manifest[bin_field]}")
                    self.assertEqual(info.create_system, 3)
                    self.assertEqual(stat.S_IMODE(info.external_attr >> 16), 0o755)

                manifest_info = zf.getinfo(f"{prefix}/manifest.json")
                self.assertEqual(manifest_info.create_system, 3)
                self.assertEqual(stat.S_IMODE(manifest_info.external_attr >> 16), 0o644)

                self.assertEqual(zf.read(f"{prefix}/{manifest['CodePathWin']}"), b"MZ-windows")
                self.assertEqual(zf.read(f"{prefix}/{manifest['CodePathMac']}"), b"MACHO-arm64")
                self.assertEqual(zf.read(f"{prefix}/{manifest['CodePathLin']}"), b"ELF-musl")

    def test_package_requires_at_least_one_binary(self):
        with TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                sdr.package(SimpleNamespace(
                    tag=None,
                    windows_binary=None,
                    macos_binary=None,
                    linux_binary=None,
                    output=Path(tmp) / "out",
                ))


if __name__ == "__main__":
    unittest.main()
