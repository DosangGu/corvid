#!/usr/bin/env python3
"""Unit tests for shared platform test harness teardown and cleanup helpers."""
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys
import time
import unittest
from unittest import mock

COMMON_DIR = Path(__file__).resolve().parent
if str(COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(COMMON_DIR))

import harness
import scenario


def _win_oserror(winerror):
    error = OSError(winerror, "windows error")
    error.winerror = winerror
    return error


class _FakeTempDir:
    def __init__(self, path, failures):
        self.name = str(path)
        self._failures = list(failures)
        self.calls = 0

    def cleanup(self):
        self.calls += 1
        if self._failures:
            raise self._failures.pop(0)


class FixtureDirectoryTests(unittest.TestCase):
    def test_retries_transient_permission_and_dir_not_empty_on_windows(self):
        fake = _FakeTempDir(
            "/tmp/fake-win-dir",
            [
                PermissionError("WinError 5"),
                _win_oserror(harness.WINDOWS_ERROR_DIR_NOT_EMPTY),
            ],
        )
        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "Path", PurePosixPath),
            mock.patch.object(harness.tempfile, "TemporaryDirectory", return_value=fake),
            mock.patch.object(harness.time, "sleep") as sleep_mock,
        ):
            with harness.fixture_directory(None, prefix="test-", timeout=5.0) as path:
                self.assertEqual(path, PurePosixPath("/tmp/fake-win-dir"))
        self.assertEqual(fake.calls, 3)
        self.assertEqual(sleep_mock.call_count, 2)

    def test_does_not_retry_non_lock_oserror_on_windows(self):
        fake = _FakeTempDir("/tmp/fake-win-dir", [_win_oserror(2)])
        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "Path", PurePosixPath),
            mock.patch.object(harness.tempfile, "TemporaryDirectory", return_value=fake),
            mock.patch.object(harness.time, "sleep") as sleep_mock,
        ):
            with self.assertRaises(OSError):
                with harness.fixture_directory(None, timeout=5.0):
                    pass
        self.assertEqual(fake.calls, 1)
        sleep_mock.assert_not_called()

    def test_does_not_retry_permission_error_on_posix(self):
        fake = _FakeTempDir("/tmp/fake-posix-dir", [PermissionError("EACCES")])
        with (
            mock.patch.object(harness.os, "name", "posix"),
            mock.patch.object(harness, "Path", PurePosixPath),
            mock.patch.object(harness.tempfile, "TemporaryDirectory", return_value=fake),
            mock.patch.object(harness.time, "sleep") as sleep_mock,
        ):
            with self.assertRaises(PermissionError):
                with harness.fixture_directory(None, timeout=5.0):
                    pass
        self.assertEqual(fake.calls, 1)
        sleep_mock.assert_not_called()

    def test_raises_after_windows_cleanup_deadline(self):
        fake = _FakeTempDir(
            "/tmp/fake-win-dir",
            [PermissionError("WinError 5"), PermissionError("WinError 5")],
        )
        clock = iter([0.0, 0.1, 1.0])
        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "Path", PurePosixPath),
            mock.patch.object(harness.tempfile, "TemporaryDirectory", return_value=fake),
            mock.patch.object(harness.time, "monotonic", side_effect=lambda: next(clock)),
            mock.patch.object(harness.time, "sleep") as sleep_mock,
            mock.patch.object(harness, "_describe_locking_processes", return_value=[]),
        ):
            with self.assertRaises(PermissionError):
                with harness.fixture_directory(None, timeout=0.5):
                    pass
        self.assertEqual(fake.calls, 2)
        self.assertEqual(sleep_mock.call_count, 1)


class StopProcessTreeTests(unittest.TestCase):
    def test_windows_uses_taskkill_tree_and_drains_pipes(self):
        process = mock.Mock()
        process.pid = 4321
        process.poll.side_effect = [None, 1]
        process.communicate.return_value = (b"", b"err")

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "kill_windows_process_tree") as taskkill_mock,
        ):
            result = harness.stop_process_tree(process, timeout=15, drain=True)

        taskkill_mock.assert_called_once_with(4321, timeout=10.0)
        process.terminate.assert_not_called()
        process.communicate.assert_called_once_with(timeout=15)
        self.assertEqual(result, (b"", b"err"))

    def test_windows_falls_back_to_terminate_if_still_alive_after_taskkill(self):
        process = mock.Mock()
        process.pid = 4321
        process.poll.side_effect = [None, None]
        process.wait.return_value = 1

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "kill_windows_process_tree") as taskkill_mock,
        ):
            code = harness.stop_process_tree(process, timeout=5, drain=False)

        taskkill_mock.assert_called_once_with(4321, timeout=5)
        process.terminate.assert_called_once_with()
        process.wait.assert_called_once_with(timeout=5)
        self.assertEqual(code, 1)

    def test_posix_escalates_to_kill_on_timeout(self):
        process = mock.Mock()
        process.pid = 999
        process.poll.return_value = None
        process.communicate.side_effect = [
            subprocess.TimeoutExpired(cmd="daemon", timeout=2),
            (b"", b""),
        ]

        with mock.patch.object(harness.os, "name", "posix"):
            result = harness.stop_process_tree(process, timeout=2, drain=True)

        process.terminate.assert_called_once_with()
        process.kill.assert_called_once_with()
        self.assertEqual(process.communicate.call_count, 2)
        self.assertEqual(result, (b"", b""))

    @unittest.skipIf(os.name == "nt", "POSIX live process smoke test")
    def test_posix_stops_live_subprocess_and_drains_stderr(self):
        process = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        stdout, stderr = harness.stop_process_tree(process, timeout=5, drain=True)
        self.assertIsNone(stdout)
        self.assertEqual(stderr, b"")
        self.assertIsNotNone(process.poll())


class WindowsProcessJobTests(unittest.TestCase):
    @unittest.skipUnless(os.name == "nt", "Windows live Job Object test")
    def test_windows_job_terminates_child_and_grandchild(self):
        job = harness.WindowsProcessJob()
        try:
            with harness.fixture_directory(prefix="cvjob-") as root:
                pid_file = root / "grandchild.pid"
                child = subprocess.Popen(
                    [
                        sys.executable,
                        "-c",
                        (
                            "import pathlib, subprocess, sys, time; "
                            "gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); "
                            f"pathlib.Path({str(pid_file)!r}).write_text(str(gc.pid)); "
                            "time.sleep(30)"
                        ),
                    ]
                )
                self.assertTrue(job.assign(child))
                deadline = time.monotonic() + 5.0
                while not pid_file.is_file() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(pid_file.is_file(), "grandchild did not write pid file")
                self.assertTrue(job.terminate_and_wait(timeout=10.0))
                self.assertEqual(job.active_processes(), 0)
                child.wait(timeout=5)
        finally:
            job.close()

    def test_running_windows_terminates_active_root_via_job(self):
        process = mock.Mock()
        process.pid = 1111
        process.poll.side_effect = [None, 1, 1]
        job = mock.Mock()
        job.assign.return_value = True
        job.terminate_and_wait.return_value = True

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "create_windows_process_job", return_value=job),
            mock.patch.object(harness.subprocess, "Popen", return_value=process),
        ):
            with scenario.running(["desktop.exe"], {}, Path("."), mock.MagicMock(), children=True) as proc:
                self.assertIs(proc, process)

        job.assign.assert_called_once_with(process)
        job.terminate_and_wait.assert_called_once_with(timeout=10.0)
        job.wait_until_empty.assert_not_called()
        job.close.assert_called_once_with()

    def test_running_windows_escalates_when_exited_root_has_surviving_descendant(self):
        process = mock.Mock()
        process.pid = 2222
        process.poll.return_value = 0
        job = mock.Mock()
        job.assign.return_value = True
        job.wait_until_empty.return_value = False
        job.terminate_and_wait.return_value = True

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "create_windows_process_job", return_value=job),
            mock.patch.object(harness.subprocess, "Popen", return_value=process),
        ):
            with scenario.running(["desktop.exe"], {}, Path("."), mock.MagicMock(), children=True):
                pass

        job.wait_until_empty.assert_called_once_with(timeout=5.0)
        job.terminate_and_wait.assert_called_once_with(timeout=10.0)
        job.close.assert_called_once_with()

    def test_running_windows_skips_terminate_when_exited_root_drains_cleanly(self):
        process = mock.Mock()
        process.pid = 3333
        process.poll.return_value = 0
        job = mock.Mock()
        job.assign.return_value = True
        job.wait_until_empty.return_value = True

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "create_windows_process_job", return_value=job),
            mock.patch.object(harness.subprocess, "Popen", return_value=process),
        ):
            with scenario.running(["desktop.exe"], {}, Path("."), mock.MagicMock(), children=True):
                pass

        job.wait_until_empty.assert_called_once_with(timeout=5.0)
        job.terminate_and_wait.assert_not_called()
        job.close.assert_called_once_with()

    def test_running_windows_falls_back_to_taskkill_when_job_assign_fails(self):
        process = mock.Mock()
        process.pid = 4444
        process.poll.side_effect = [None, None, 1]
        job = mock.Mock()
        job.assign.return_value = False

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "create_windows_process_job", return_value=job),
            mock.patch.object(harness, "kill_windows_process_tree") as taskkill_mock,
            mock.patch.object(harness.subprocess, "Popen", return_value=process),
        ):
            with scenario.running(["desktop.exe"], {}, Path("."), mock.MagicMock(), children=True):
                pass

        job.assign.assert_called_once_with(process)
        taskkill_mock.assert_called_once_with(4444, timeout=10.0)
        process.terminate.assert_called_once_with()
        job.close.assert_called_once_with()

    def test_managed_process_windows_drains_pipes_on_active_root(self):
        process = mock.Mock()
        process.pid = 5555
        process.poll.side_effect = [None, 1, 1]
        process.communicate.return_value = (b"", b"stderr")
        job = mock.Mock()
        job.assign.return_value = True
        job.terminate_and_wait.return_value = True

        with (
            mock.patch.object(harness.os, "name", "nt"),
            mock.patch.object(harness, "create_windows_process_job", return_value=job),
            mock.patch.object(harness.subprocess, "Popen", return_value=process),
        ):
            with harness.managed_process(["daemon.exe"], children=True, drain=True):
                pass

        job.terminate_and_wait.assert_called_once_with(timeout=10.0)
        process.communicate.assert_called_once_with(timeout=10.0)
        job.close.assert_called_once_with()

    @unittest.skipIf(os.name == "nt", "POSIX managed_process live tree test")
    def test_managed_process_posix_terminates_child_tree_and_drains(self):
        with harness.fixture_directory(prefix="cvmp-") as root:
            pid_file = root / "grandchild.pid"
            script = (
                "import pathlib, subprocess, sys, time; "
                "gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); "
                f"pathlib.Path({str(pid_file)!r}).write_text(str(gc.pid)); "
                "time.sleep(30)"
            )
            with harness.managed_process(
                [sys.executable, "-c", script],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                children=True,
                drain=True,
            ) as proc:
                deadline = time.monotonic() + 5.0
                while not pid_file.is_file() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(pid_file.is_file(), "grandchild did not write pid file")
                gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
            self.assertIsNotNone(proc.poll())
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                try:
                    os.kill(gc_pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                self.fail(f"grandchild pid {gc_pid} survived managed_process exit")


if __name__ == "__main__":
    unittest.main()
