#!/usr/bin/env python3
"""Unit tests for deploy/release.py SemVer parsing and --latest guard."""
import hashlib
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import release


class ReleaseTests(unittest.TestCase):
    def test_parse_version(self):
        self.assertEqual(release.parse_version("0.14.0"), (0, 14, 0, None))
        self.assertEqual(release.parse_version("1.2.3-rc.1"), (1, 2, 3, "rc.1"))
        for invalid in ("", "01.0.0", "1.2", "v0.14.0", "1.2.3+build"):
            with self.subTest(version=invalid):
                with self.assertRaises(ValueError):
                    release.parse_version(invalid)

    def test_should_mark_latest(self):
        self.assertTrue(release.should_mark_latest("0.14.0", []))
        self.assertTrue(release.should_mark_latest("0.14.1", [(0, 14, 0)]))
        self.assertTrue(release.should_mark_latest("0.15.0", [(0, 14, 1)]))
        self.assertFalse(release.should_mark_latest("0.14.1", [(0, 14, 0), (0, 15, 0)]))
        self.assertTrue(release.should_mark_latest("0.10.0", [(0, 9, 5)]))
        self.assertFalse(release.should_mark_latest("0.15.0-rc.1", [(0, 14, 0)]))

    def test_published_stable_versions_paginated_and_filtered(self):
        pages = [
            [
                {"tag_name": "v0.14.0", "draft": False, "prerelease": False},
                {"tag_name": "v0.15.0-rc.1", "draft": False, "prerelease": True},
                {"tag_name": "v0.15.0", "draft": True, "prerelease": False},
                {"tag_name": "not-a-version", "draft": False, "prerelease": False},
            ],
            [
                {"tag_name": "v0.13.3", "draft": False, "prerelease": False},
                {"tag_name": "v0.14.1-beta.1", "draft": False, "prerelease": False},
            ],
        ]
        completed = subprocess.CompletedProcess(args=["gh"], returncode=0, stdout=json.dumps(pages), stderr="")
        with patch("release.subprocess.run", return_value=completed) as mock_run:
            versions = release.published_stable_versions()
        self.assertEqual(versions, [(0, 14, 0), (0, 13, 3)])
        cmd = mock_run.call_args.args[0]
        self.assertEqual(cmd[:4], ["gh", "api", "--paginate", "--slurp"])
        self.assertNotIn("--repo", cmd)

    def _run_publish(self, version, published_versions):
        with TemporaryDirectory() as tmp:
            assets_dir = Path(tmp)
            asset_path = assets_dir / "corvid.tar.gz"
            asset_bytes = b"synthetic-archive"
            asset_path.write_bytes(asset_bytes)
            sha = hashlib.sha256(asset_bytes).hexdigest()
            revision = "a" * 40
            manifest = {
                "version": version,
                "source_revision": revision,
                "assets": [{"name": "corvid.tar.gz", "size": len(asset_bytes), "sha256": sha}],
            }
            (assets_dir / "release-manifest.json").write_text(json.dumps(manifest))

            gh_calls = []

            def fake_gh(*arguments, **kwargs):
                gh_calls.append(arguments)
                if arguments[:2] == ("release", "view") and "isDraft" in arguments:
                    return subprocess.CompletedProcess(args=arguments, returncode=1, stdout="", stderr="")
                if arguments[:2] == ("release", "view") and "assets" in arguments:
                    payload = {
                        "assets": [
                            {"name": "corvid.tar.gz", "size": len(asset_bytes)},
                            {"name": "release-manifest.json", "size": (assets_dir / "release-manifest.json").stat().st_size},
                        ]
                    }
                    return subprocess.CompletedProcess(args=arguments, returncode=0, stdout=json.dumps(payload), stderr="")
                return subprocess.CompletedProcess(args=arguments, returncode=0, stdout="", stderr="")

            with (
                patch.dict("os.environ", {"GITHUB_REF": f"refs/tags/v{version}"}),
                patch("release.validate", return_value=version),
                patch("release.subprocess.check_output", return_value=f"{revision}\n"),
                patch("release.published_stable_versions", return_value=published_versions) as mock_pub,
                patch("release.gh", side_effect=fake_gh),
            ):
                release.publish(assets_dir)
            return gh_calls, mock_pub

    def test_publish_marks_latest_when_newest_stable(self):
        gh_calls, mock_pub = self._run_publish("0.15.0", [(0, 14, 0)])
        mock_pub.assert_called_once()
        edit_call = [c for c in gh_calls if c[:2] == ("release", "edit")][0]
        self.assertIn("--prerelease=false", edit_call)
        self.assertIn("--latest=true", edit_call)

    def test_publish_does_not_mark_latest_for_older_minor_patch(self):
        gh_calls, mock_pub = self._run_publish("0.14.1", [(0, 14, 0), (0, 15, 0)])
        mock_pub.assert_called_once()
        edit_call = [c for c in gh_calls if c[:2] == ("release", "edit")][0]
        self.assertIn("--prerelease=false", edit_call)
        self.assertIn("--latest=false", edit_call)

    def test_publish_prerelease_skips_published_lookup(self):
        gh_calls, mock_pub = self._run_publish("0.15.0-rc.1", [(0, 14, 0)])
        mock_pub.assert_not_called()
        edit_call = [c for c in gh_calls if c[:2] == ("release", "edit")][0]
        self.assertIn("--prerelease=true", edit_call)
        self.assertIn("--latest=false", edit_call)


if __name__ == "__main__":
    unittest.main()
