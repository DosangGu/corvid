#!/usr/bin/env python3
"""Unit tests for deploy/plugin_release.py."""
import json
from pathlib import Path
import tarfile
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
import zipfile

import plugin_release


class PluginReleaseTests(unittest.TestCase):
    def test_validate_and_parse_plugin_tags(self):
        slug, ver = plugin_release.parse_plugin_tag("plugin-agent-deck-v0.1.0")
        self.assertEqual((slug, ver), ("agent-deck", "0.1.0"))
        with self.assertRaises(ValueError):
            plugin_release.parse_plugin_tag("v0.24.5")
        with self.assertRaises(ValueError):
            plugin_release.parse_plugin_tag("plugin/agent-deck/v0.1.0")

        for plugin_slug in plugin_release.PLUGIN_CONFIGS:
            version, _ = plugin_release.validate_plugin(plugin_slug)
            plugin_release.validate_plugin(plugin_slug, f"plugin-{plugin_slug}-v{version}")

    def test_package_and_update_registry_merges_versions_and_targets(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            out = root / "dist"
            linux_bin = root / "corvid-ai-agents"
            linux_bin.write_bytes(b"#!/bin/sh\necho ai\n")
            win_bin = root / "corvid-ai-agents.exe"
            win_bin.write_bytes(b"MZ")

            plugin_release.package_plugin(SimpleNamespace(
                plugin="ai-agents",
                target="x86_64-unknown-linux-musl",
                tag="plugin-ai-agents-v0.1.0",
                binary=linux_bin,
                macos_app=None,
                output=out,
            ))
            plugin_release.package_plugin(SimpleNamespace(
                plugin="ai-agents",
                target="x86_64-pc-windows-msvc",
                tag="plugin-ai-agents-v0.1.0",
                binary=win_bin,
                macos_app=None,
                output=out,
            ))

            tar_path = out / "corvid-ai-agents-0.1.0-x86_64-unknown-linux-musl.tar.gz"
            zip_path = out / "corvid-ai-agents-0.1.0-x86_64-pc-windows-msvc.zip"
            self.assertTrue(tar_path.is_file())
            self.assertTrue(zip_path.is_file())
            with tarfile.open(tar_path) as tf:
                self.assertEqual(sorted(tf.getnames()), ["LICENSE", "corvid-ai-agents", "plugin.json"])
            with zipfile.ZipFile(zip_path) as zf:
                self.assertEqual(sorted(zf.namelist()), ["LICENSE", "corvid-ai-agents.exe", "plugin.json"])

            reg_path = out / "registry.json"
            plugin_release.update_registry(SimpleNamespace(
                registry=None,
                release_meta=[
                    out / "ai-agents-x86_64-unknown-linux-musl.meta.json",
                    out / "ai-agents-x86_64-pc-windows-msvc.meta.json",
                ],
                output=reg_path,
            ))

            reg = json.loads(reg_path.read_text(encoding="utf-8"))
            self.assertEqual(reg["schema_version"], 2)
            self.assertEqual(len(reg["plugins"]), 1)
            entry = reg["plugins"][0]
            self.assertEqual(entry["id"], "corvid.ai-agents")
            self.assertEqual(entry["latest_version"], "0.1.0")
            self.assertIn("x86_64-unknown-linux-musl", entry["releases"][0]["assets"])
            self.assertIn("x86_64-pc-windows-msvc", entry["releases"][0]["assets"])


if __name__ == "__main__":
    unittest.main()
