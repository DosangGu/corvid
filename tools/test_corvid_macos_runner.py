#!/usr/bin/env python3
"""Unit tests for tools/corvid-macos-runner session state and caffeinate controls."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().with_name("corvid-macos-runner")


def read_state(state_file: Path) -> dict[str, str]:
    data: dict[str, str] = {}
    for line in state_file.read_text(encoding="utf-8").splitlines():
        key, value = line.split("=", 1)
        data[key] = value
    return data


def write_state(
    state_file: Path,
    *,
    pid: int,
    started_at: int,
    deadline: int,
    caffeinate: str = "1",
    caffeinate_pid: str = "",
) -> None:
    state_file.write_text(
        "\n".join(
            [
                f"PID={pid}",
                f"STARTED_AT={started_at}",
                f"DEADLINE={deadline}",
                f"CAFFEINATE={caffeinate}",
                f"CAFFEINATE_PID={caffeinate_pid}",
            ]
        )
        + "\n",
        encoding="utf-8",
    )


class CorvidMacosRunnerTests(unittest.TestCase):
    def run_cli(self, runner_dir: Path, *args: str) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ, CORVID_RUNNER_DIR=str(runner_dir))
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )

    def test_bash_syntax(self) -> None:
        result = subprocess.run(
            ["bash", "-n", str(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_help_documents_caffeinate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = self.run_cli(Path(tmp), "--help")
        self.assertEqual(result.returncode, 0, result.stderr)
        for token in (
            "--caffeinate",
            "--no-caffeinate",
            "caffeinate <on|off|status>",
            "extend <duration> [--caffeinate|--no-caffeinate]",
        ):
            self.assertIn(token, result.stdout)

    def test_extend_and_set_ttl_preserve_and_override_caffeinate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp)
            state_file = runner_dir / ".session.state"
            dummy = subprocess.Popen(["sleep", "30"])
            caff = subprocess.Popen(["sleep", "30"])
            try:
                now = int(time.time())
                initial_deadline = now + 600
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 60,
                    deadline=initial_deadline,
                    caffeinate="1",
                    caffeinate_pid=str(caff.pid),
                )

                extended = self.run_cli(runner_dir, "extend", "30m")
                self.assertEqual(extended.returncode, 0, extended.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 1800)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))

                disabled = self.run_cli(runner_dir, "extend", "--no-caffeinate", "15m")
                self.assertEqual(disabled.returncode, 0, disabled.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 2700)
                self.assertEqual(state["CAFFEINATE"], "0")

                reset = self.run_cli(runner_dir, "set-ttl", "45m", "--caffeinate")
                self.assertEqual(reset.returncode, 0, reset.stderr)
                state = read_state(state_file)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertGreaterEqual(int(state["DEADLINE"]), now + 2690)
                self.assertLessEqual(int(state["DEADLINE"]), now + 2720)
            finally:
                for proc in (dummy, caff):
                    proc.terminate()
                    proc.wait(timeout=5)

    def test_caffeinate_subcommand_toggles_and_signals(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp)
            state_file = runner_dir / ".session.state"
            sig_log = runner_dir / "usr1.log"
            ready_file = runner_dir / "ready"
            dummy = subprocess.Popen(
                [
                    "bash",
                    "-c",
                    f"trap 'echo USR1 >> {sig_log}' USR1; touch {ready_file}; while :; do sleep 0.2; done",
                ]
            )
            caff = subprocess.Popen(["sleep", "30"])
            try:
                ready_deadline = time.monotonic() + 2.0
                while time.monotonic() < ready_deadline and not ready_file.exists():
                    time.sleep(0.02)
                self.assertTrue(ready_file.exists(), "Dummy session did not install USR1 trap")

                now = int(time.time())
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 30,
                    deadline=now + 600,
                    caffeinate="1",
                    caffeinate_pid=str(caff.pid),
                )

                def wait_for_signals(count: int) -> None:
                    deadline = time.monotonic() + 2.0
                    while time.monotonic() < deadline:
                        if sig_log.exists() and len(sig_log.read_text(encoding="utf-8").splitlines()) >= count:
                            return
                        time.sleep(0.05)
                    observed = 0
                    if sig_log.exists():
                        observed = len(sig_log.read_text(encoding="utf-8").splitlines())
                    self.fail(f"Expected >= {count} USR1 signal(s), saw {observed}")

                status = self.run_cli(runner_dir, "caffeinate", "status")
                self.assertEqual(status.returncode, 0, status.stderr)
                self.assertIn(f"Caffeinate: active (PID {caff.pid}, -d -i)", status.stdout)

                off = self.run_cli(runner_dir, "caffeinate", "off")
                self.assertEqual(off.returncode, 0, off.stderr)
                self.assertEqual(read_state(state_file)["CAFFEINATE"], "0")
                wait_for_signals(1)

                on = self.run_cli(runner_dir, "caffeinate", "on")
                self.assertEqual(on.returncode, 0, on.stderr)
                self.assertEqual(read_state(state_file)["CAFFEINATE"], "1")
                wait_for_signals(2)
            finally:
                for proc in (dummy, caff):
                    proc.terminate()
                    proc.wait(timeout=5)

    def test_shorten_and_graceful_stop_preserve_caffeinate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp)
            state_file = runner_dir / ".session.state"
            dummy = subprocess.Popen(["sleep", "30"])
            caff = subprocess.Popen(["sleep", "30"])
            try:
                now = int(time.time())
                initial_deadline = now + 3600
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 30,
                    deadline=initial_deadline,
                    caffeinate="1",
                    caffeinate_pid=str(caff.pid),
                )

                shortened = self.run_cli(runner_dir, "shorten", "15m")
                self.assertEqual(shortened.returncode, 0, shortened.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline - 900)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))

                stopped = self.run_cli(runner_dir, "stop")
                self.assertEqual(stopped.returncode, 0, stopped.stderr)
                state = read_state(state_file)
                self.assertLessEqual(int(state["DEADLINE"]), int(time.time()) + 2)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))
            finally:
                for proc in (dummy, caff):
                    proc.terminate()
                    proc.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
