#!/usr/bin/env python3
"""Exercise DMG creation retries and macOS signing/notarization helpers without macOS tools."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import stat
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import macos_package
from macos_package import create_dmg


class CreateDmgTests(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(TemporaryDirectory()))
        self.volume = self.directory / "volume"
        self.volume.mkdir()
        self.artifact = self.directory / "Corvid.dmg"
        self.stderr = self.enterContext(redirect_stderr(StringIO()))
        self.sleep = self.enterContext(patch("macos_package.time.sleep"))

    def run_create(self, errors):
        def run(command, **kwargs):
            self.assertEqual(Path(command[-1]), self.artifact)
            self.assertEqual(kwargs["env"]["LC_ALL"], "C")
            self.assertFalse(self.artifact.exists(), "Retry must remove the partial image")
            error = next(errors)
            self.artifact.write_bytes(b"partial image" if error else b"complete image")
            return subprocess.CompletedProcess(command, 1 if error else 0, stderr=error)

        return self.enterContext(patch("macos_package.subprocess.run", side_effect=run))

    def test_success_keeps_the_image_without_retrying(self):
        run = self.run_create(iter([""]))
        create_dmg(self.volume, self.artifact)
        self.assertEqual(run.call_count, 1)
        self.sleep.assert_not_called()
        self.assertEqual(self.artifact.read_bytes(), b"complete image")

    def test_resource_busy_retries_with_backoff_and_removes_partial_images(self):
        error = "hdiutil: create failed - Resource busy\n"
        run = self.run_create(iter([error, error, ""]))
        create_dmg(self.volume, self.artifact)
        self.assertEqual(run.call_count, 3)
        self.assertEqual([call.args[0] for call in self.sleep.call_args_list], [5, 10])
        self.assertEqual(self.artifact.read_bytes(), b"complete image")
        self.assertEqual(self.stderr.getvalue().count(error), 2)

    def test_persistent_resource_busy_fails_after_three_attempts(self):
        error = "hdiutil: create failed - Resource busy\n"
        run = self.run_create(iter([error] * 3))
        with self.assertRaises(subprocess.CalledProcessError) as failure:
            create_dmg(self.volume, self.artifact)
        self.assertEqual(run.call_count, 3)
        self.assertEqual(self.sleep.call_count, 2)
        self.assertEqual(failure.exception.stderr, error)

    def test_other_failures_are_reported_without_retrying(self):
        error = "hdiutil: create failed - No space left on device\n"
        run = self.run_create(iter([error]))
        with self.assertRaises(subprocess.CalledProcessError) as failure:
            create_dmg(self.volume, self.artifact)
        self.assertEqual(run.call_count, 1)
        self.sleep.assert_not_called()
        self.assertEqual(failure.exception.stderr, error)
        self.assertEqual(self.stderr.getvalue(), error)


class SigningAndNotarizationTests(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(TemporaryDirectory()))
        self.key_file = self.directory / "AuthKey.p8"
        self.key_file.write_text("fake-key", encoding="utf-8")
        self.stdout = self.enterContext(redirect_stdout(StringIO()))
        self.stderr = self.enterContext(redirect_stderr(StringIO()))
        self.sleep = self.enterContext(patch("macos_package.time.sleep"))

    def env(self, **overrides):
        base = {
            "CORVID_MACOS_SIGN_IDENTITY": "",
            "CORVID_MACOS_KEYCHAIN": "",
            "CORVID_MACOS_NOTARIZE": "",
            "CORVID_APPLE_API_KEY_PATH": "",
            "CORVID_APPLE_API_KEY_ID": "",
            "CORVID_APPLE_API_ISSUER_ID": "",
        }
        base.update(overrides)
        return patch.dict(os.environ, base, clear=False)

    def test_sign_uses_adhoc_when_identity_is_unset(self):
        target = self.directory / "Corvid.app"
        with self.env(), patch("macos_package.run") as run:
            macos_package.sign(target)
        run.assert_called_once_with(
            "codesign", "--force", "--sign", "-", "--timestamp=none", target,
        )

    def test_sign_uses_developer_id_runtime_and_keychain(self):
        target = self.directory / "Corvid.app"
        entitlements = self.directory / "entitlements.plist"
        with self.env(
            CORVID_MACOS_SIGN_IDENTITY="Developer ID Application: Test (TEAM123456)",
            CORVID_MACOS_KEYCHAIN="/tmp/signing.keychain-db",
        ), patch("macos_package.run") as run:
            macos_package.sign(target, entitlements=entitlements)
            macos_package.sign(self.directory / "Corvid.dmg", runtime=False)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(run.call_args_list[0].args, (
            "codesign", "--force", "--sign", "Developer ID Application: Test (TEAM123456)",
            "--timestamp", "--options", "runtime", "--keychain", "/tmp/signing.keychain-db",
            "--entitlements", str(entitlements), target,
        ))
        self.assertEqual(run.call_args_list[1].args, (
            "codesign", "--force", "--sign", "Developer ID Application: Test (TEAM123456)",
            "--timestamp", "--keychain", "/tmp/signing.keychain-db",
            self.directory / "Corvid.dmg",
        ))

    def test_notarize_requires_signing_identity(self):
        with self.env(CORVID_MACOS_NOTARIZE="1"):
            with self.assertRaisesRegex(ValueError, "CORVID_MACOS_SIGN_IDENTITY"):
                macos_package.notarize_enabled()

    def test_verify_developer_id_checks_authority_and_runtime(self):
        target = self.directory / "corvid"
        good = (
            "CodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=1+2\n"
            "Authority=Developer ID Application: Test (TEAM123456)\n"
        )
        with patch("macos_package.subprocess.run", return_value=subprocess.CompletedProcess([], 0, stderr=good)):
            macos_package.verify_developer_id(target, require_runtime=True)
        no_runtime = (
            "CodeDirectory v=20400 size=100 flags=0x0(none) hashes=1+2\n"
            "Authority=Developer ID Application: Test (TEAM123456)\n"
        )
        with patch("macos_package.subprocess.run", return_value=subprocess.CompletedProcess([], 0, stderr=no_runtime)):
            macos_package.verify_developer_id(target, require_runtime=False)
            with self.assertRaisesRegex(ValueError, "Hardened Runtime"):
                macos_package.verify_developer_id(target, require_runtime=True)

    def test_notarize_archive_succeeds_and_fetches_log_on_failure(self):
        archive = self.directory / "Corvid.dmg"
        env_ctx = self.env(
            CORVID_MACOS_SIGN_IDENTITY="Developer ID Application: Test (TEAM123456)",
            CORVID_MACOS_NOTARIZE="1",
            CORVID_APPLE_API_KEY_PATH=str(self.key_file),
            CORVID_APPLE_API_KEY_ID="KEYID12345",
            CORVID_APPLE_API_ISSUER_ID="00000000-0000-0000-0000-000000000000",
        )
        with env_ctx, patch(
            "macos_package.subprocess.run",
            return_value=subprocess.CompletedProcess(
                [], 0, stdout=json.dumps({"id": "sub-1", "status": "Accepted"}), stderr="",
            ),
        ) as sub_run:
            macos_package.notarize_archive(archive)
        self.assertEqual(sub_run.call_count, 1)
        self.assertIn("status=Accepted", self.stdout.getvalue())

        responses = [
            subprocess.CompletedProcess(
                [], 0, stdout=json.dumps({"id": "sub-2", "status": "Invalid"}), stderr="",
            ),
            subprocess.CompletedProcess([], 0, stdout='{"issues":[{"message":"unsigned"}]}', stderr=""),
        ]
        with env_ctx, patch("macos_package.subprocess.run", side_effect=responses) as sub_run:
            with self.assertRaisesRegex(RuntimeError, "sub-2.*Invalid"):
                macos_package.notarize_archive(archive)
        self.assertEqual(sub_run.call_count, 2)
        self.assertEqual(sub_run.call_args_list[1].args[0][:3], ["xcrun", "notarytool", "log"])
        self.assertIn("unsigned", self.stderr.getvalue())

    def test_staple_retries_then_validates(self):
        target = self.directory / "Corvid.app"
        responses = [
            subprocess.CompletedProcess(["xcrun", "stapler", "staple", str(target)], 65, stdout="", stderr="CloudKit delay\n"),
            subprocess.CompletedProcess(["xcrun", "stapler", "staple", str(target)], 0, stdout="Worked\n", stderr=""),
        ]
        with patch("macos_package.subprocess.run", side_effect=responses) as sub_run, patch("macos_package.run") as run:
            macos_package.staple(target)
        self.assertEqual(sub_run.call_count, 2)
        self.assertEqual([call.args[0] for call in self.sleep.call_args_list], [10])
        run.assert_called_once_with("xcrun", "stapler", "validate", target)

    def test_sign_binaries_signs_verifies_and_notarizes(self):
        cli = self.directory / "corvid"
        daemon = self.directory / "corvidd"
        cli.write_bytes(b"cli")
        daemon.write_bytes(b"daemon")
        cli.chmod(0o644)
        daemon.chmod(0o644)
        events = []
        original_chmod = Path.chmod

        def record_chmod(path, mode, *args, **kwargs):
            if path in (cli.resolve(), daemon.resolve()):
                events.append(("chmod", path, mode))
            return original_chmod(path, mode, *args, **kwargs)

        def record_sign(path, **kwargs):
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o755)
            events.append(("sign", path))

        with self.env(
            CORVID_MACOS_SIGN_IDENTITY="Developer ID Application: Test (TEAM123456)",
            CORVID_MACOS_NOTARIZE="1",
            CORVID_APPLE_API_KEY_PATH=str(self.key_file),
            CORVID_APPLE_API_KEY_ID="KEYID12345",
            CORVID_APPLE_API_ISSUER_ID="00000000-0000-0000-0000-000000000000",
        ), patch("macos_package.sys.platform", "darwin"), \
             patch.object(Path, "chmod", autospec=True, side_effect=record_chmod), \
             patch("macos_package.sign", side_effect=record_sign) as sign, \
             patch("macos_package.verify_developer_id") as verify_dev, \
             patch("macos_package.run") as run, \
             patch("macos_package.notarize_archive") as notarize_archive:
            macos_package.sign_binaries([cli, daemon])
        self.assertEqual(events, [
            ("chmod", cli.resolve(), 0o755),
            ("sign", cli.resolve()),
            ("chmod", daemon.resolve(), 0o755),
            ("sign", daemon.resolve()),
        ])
        self.assertEqual(sign.call_count, 2)
        self.assertEqual(verify_dev.call_count, 2)
        self.assertEqual(run.call_args_list[0].args, ("codesign", "--verify", "--strict", cli.resolve()))
        self.assertEqual(run.call_args_list[1].args, ("codesign", "--verify", "--strict", daemon.resolve()))
        self.assertEqual(run.call_args_list[2].args[:4], ("/usr/bin/ditto", "-c", "-k", unittest.mock.ANY))
        notarize_archive.assert_called_once()


if __name__ == "__main__":
    unittest.main()
