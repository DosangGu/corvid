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
    idle_timeout: str | None = None,
    idle_since: str | None = None,
) -> None:
    lines = [
        f"PID={pid}",
        f"STARTED_AT={started_at}",
        f"DEADLINE={deadline}",
        f"CAFFEINATE={caffeinate}",
        f"CAFFEINATE_PID={caffeinate_pid}",
    ]
    if idle_timeout is not None:
        lines.append(f"IDLE_TIMEOUT={idle_timeout}")
    if idle_since is not None:
        lines.append(f"IDLE_SINCE={idle_since}")
    state_file.write_text("\n".join(lines) + "\n", encoding="utf-8")


def write_executable(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


def wait_for(predicate, *, timeout: float = 10.0, interval: float = 0.05, message: str = "Condition timed out") -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(interval)
    raise AssertionError(message)


class CorvidMacosRunnerTests(unittest.TestCase):
    def run_cli(
        self,
        runner_dir: Path,
        *args: str,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ, CORVID_RUNNER_DIR=str(runner_dir))
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )

    def make_harness(
        self,
        root: Path,
        *,
        run_sh_body: str = "while :; do sleep 0.2; done\n",
    ) -> tuple[Path, Path, Path, dict[str, str]]:
        runner_dir = root / "runner"
        bin_dir = root / "bin"
        runner_dir.mkdir()
        bin_dir.mkdir()
        gh_log = root / "gh.log"

        write_executable(
            bin_dir / "gh",
            f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "{gh_log}"
if [[ "${{1:-}}" == "api" ]]; then
  printf 'fake-token\\n'
fi
exit 0
""",
        )
        write_executable(
            bin_dir / "caffeinate-stub",
            """#!/usr/bin/env bash
trap 'exit 0' INT TERM
while :; do
  sleep 0.2
done
""",
        )
        write_executable(
            runner_dir / "config.sh",
            """#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "remove" ]]; then
  rm -f .runner
else
  touch .runner
fi
exit 0
""",
        )
        write_executable(
            runner_dir / "run.sh",
            "#!/usr/bin/env bash\n" + run_sh_body,
        )

        env = dict(
            os.environ,
            PATH=f"{bin_dir}:{os.environ.get('PATH', '')}",
            CORVID_RUNNER_DIR=str(runner_dir),
            CORVID_RUNNER_SKIP_PREREQS="1",
            CORVID_RUNNER_POLL_INTERVAL="0.1",
            CORVID_CAFFEINATE_BIN=str(bin_dir / "caffeinate-stub"),
        )
        return runner_dir, gh_log, runner_dir / ".session.state", env

    def start_runner(
        self,
        root: Path,
        env: dict[str, str],
        *args: str,
    ) -> tuple[subprocess.Popen[str], Path]:
        log_path = root / f"runner-{time.monotonic_ns()}.log"
        log_file = log_path.open("w", encoding="utf-8")
        proc = subprocess.Popen(
            ["bash", str(SCRIPT), *args],
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )
        # Child inherits the duplicated FD, so close our copy cleanly.
        log_file.close()
        return proc, log_path

    def test_bash_syntax(self) -> None:
        result = subprocess.run(
            ["bash", "-n", str(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_help_documents_caffeinate_and_idle_controls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = self.run_cli(Path(tmp), "--help")
        self.assertEqual(result.returncode, 0, result.stderr)
        for token in (
            "default max TTL: 60m",
            "--idle-timeout <dur>",
            "--no-idle-timeout",
            "--no-limit",
            "set-idle <dur|0>",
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
                    idle_timeout="1800",
                    idle_since=str(now - 60),
                )

                extended = self.run_cli(runner_dir, "extend", "30m")
                self.assertEqual(extended.returncode, 0, extended.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 1800)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))
                self.assertEqual(state["IDLE_TIMEOUT"], "1800")
                self.assertGreaterEqual(int(state["IDLE_SINCE"]), now)

                disabled = self.run_cli(runner_dir, "extend", "--no-caffeinate", "15m")
                self.assertEqual(disabled.returncode, 0, disabled.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 2700)
                self.assertEqual(state["CAFFEINATE"], "0")
                self.assertEqual(state["IDLE_TIMEOUT"], "1800")

                reset = self.run_cli(runner_dir, "set-ttl", "45m", "--caffeinate")
                self.assertEqual(reset.returncode, 0, reset.stderr)
                state = read_state(state_file)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertGreaterEqual(int(state["DEADLINE"]), now + 2690)
                self.assertLessEqual(int(state["DEADLINE"]), now + 2720)
                self.assertEqual(state["IDLE_TIMEOUT"], "1800")
                self.assertGreaterEqual(int(state["IDLE_SINCE"]), now)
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
                initial_idle_since = now - 30
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 30,
                    deadline=initial_deadline,
                    caffeinate="1",
                    caffeinate_pid=str(caff.pid),
                    idle_timeout="900",
                    idle_since=str(initial_idle_since),
                )

                shortened = self.run_cli(runner_dir, "shorten", "15m")
                self.assertEqual(shortened.returncode, 0, shortened.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline - 900)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))
                self.assertEqual(state["IDLE_TIMEOUT"], "900")
                self.assertEqual(int(state["IDLE_SINCE"]), initial_idle_since)

                stopped = self.run_cli(runner_dir, "stop")
                self.assertEqual(stopped.returncode, 0, stopped.stderr)
                state = read_state(state_file)
                self.assertLessEqual(int(state["DEADLINE"]), int(time.time()) + 2)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], str(caff.pid))
                self.assertEqual(state["IDLE_TIMEOUT"], "900")
                self.assertEqual(int(state["IDLE_SINCE"]), initial_idle_since)
            finally:
                for proc in (dummy, caff):
                    proc.terminate()
                    proc.wait(timeout=5)

    def test_set_idle_updates_state_and_signals(self) -> None:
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
                wait_for(ready_file.exists, timeout=2.0, message="Dummy session did not install USR1 trap")
                now = int(time.time())
                deadline = now + 3600
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 120,
                    deadline=deadline,
                    caffeinate="1",
                    caffeinate_pid=str(caff.pid),
                    idle_timeout="0",
                    idle_since=str(now - 120),
                )

                enabled = self.run_cli(runner_dir, "set-idle", "30m")
                self.assertEqual(enabled.returncode, 0, enabled.stderr)
                state = read_state(state_file)
                self.assertEqual(state["IDLE_TIMEOUT"], "1800")
                self.assertGreaterEqual(int(state["IDLE_SINCE"]), now)
                self.assertEqual(int(state["DEADLINE"]), deadline)
                self.assertEqual(state["CAFFEINATE"], "1")
                wait_for(
                    lambda: sig_log.exists() and len(sig_log.read_text(encoding="utf-8").splitlines()) >= 1,
                    timeout=2.0,
                    message="Expected USR1 after set-idle 30m",
                )

                disabled = self.run_cli(runner_dir, "set-idle", "0")
                self.assertEqual(disabled.returncode, 0, disabled.stderr)
                state = read_state(state_file)
                self.assertEqual(state["IDLE_TIMEOUT"], "0")
                self.assertEqual(int(state["DEADLINE"]), deadline)
                self.assertEqual(state["CAFFEINATE"], "1")
                wait_for(
                    lambda: sig_log.exists() and len(sig_log.read_text(encoding="utf-8").splitlines()) >= 2,
                    timeout=2.0,
                    message="Expected USR1 after set-idle 0",
                )
            finally:
                for proc in (dummy, caff):
                    proc.terminate()
                    proc.wait(timeout=5)

    def test_start_defaults_to_60m_ttl_and_no_idle_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "start")
            try:
                wait_for(
                    lambda: state_file.exists() and "CAFFEINATE_PID=" in state_file.read_text(encoding="utf-8"),
                    message="Runner did not initialize session state",
                )
                wait_for(
                    lambda: gh_log.exists() and "variable set MACOS_SELF_HOSTED_ENABLED" in gh_log.read_text(encoding="utf-8"),
                    message="Runner did not enable repository variable",
                )
                state = read_state(state_file)
                started_at = int(state["STARTED_AT"])
                self.assertEqual(int(state["DEADLINE"]), started_at + 3600)
                self.assertEqual(state["IDLE_TIMEOUT"], "0")
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertTrue(state["CAFFEINATE_PID"].isdigit())

                stop_res = self.run_cli(runner_dir, "stop", "--now", extra_env=env)
                self.assertEqual(stop_res.returncode, 0, stop_res.stderr)
                proc.wait(timeout=15)
                self.assertFalse(state_file.exists())
                gh_calls = gh_log.read_text(encoding="utf-8")
                self.assertIn("--body true", gh_calls)
                self.assertIn("--body false", gh_calls)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertIn("Max time limit: 1h 00m 00s", output)
            self.assertIn("Idle timeout: none.", output)

    def test_start_flag_variants(self) -> None:
        cases = [
            ("explicit", ["--ttl", "3h", "--idle-timeout", "1h"], {}, 10800, 3600),
            ("no_limit_with_idle", ["--no-limit", "--idle-timeout", "1h"], {}, 0, 3600),
            ("no_limit_overrides_env_idle", ["--no-limit"], {"CORVID_RUNNER_DEFAULT_IDLE_TIMEOUT": "1h"}, 0, 0),
            ("no_idle_keeps_default_ttl", ["--no-idle-timeout"], {"CORVID_RUNNER_DEFAULT_IDLE_TIMEOUT": "1h"}, 3600, 0),
        ]
        for name, args, extra_env, expected_ttl, expected_idle in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                runner_dir, _gh_log, state_file, env = self.make_harness(root)
                env.update(extra_env)
                proc, _log_path = self.start_runner(root, env, *args)
                try:
                    wait_for(
                        lambda: state_file.exists() and "IDLE_TIMEOUT=" in state_file.read_text(encoding="utf-8"),
                        message=f"Runner did not write state for {name}",
                    )
                    state = read_state(state_file)
                    started_at = int(state["STARTED_AT"])
                    if expected_ttl == 0:
                        self.assertEqual(int(state["DEADLINE"]), 0)
                    else:
                        self.assertEqual(int(state["DEADLINE"]), started_at + expected_ttl)
                    self.assertEqual(int(state["IDLE_TIMEOUT"]), expected_idle)
                    stop_res = self.run_cli(runner_dir, "stop", "--now", extra_env=env)
                    self.assertEqual(stop_res.returncode, 0, stop_res.stderr)
                    proc.wait(timeout=15)
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        proc.wait(timeout=10)

    def test_idle_timeout_expires_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _runner_dir, gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "--ttl", "30s", "--idle-timeout", "1s")
            try:
                exit_code = proc.wait(timeout=20)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertEqual(exit_code, 0, output)
            self.assertIn("Session ended due to idle timeout.", output)
            self.assertFalse(state_file.exists())
            gh_calls = gh_log.read_text(encoding="utf-8")
            self.assertIn("--body true", gh_calls)
            self.assertIn("--body false", gh_calls)

    def test_job_completion_resets_idle_timer(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            count_file = root / "slot-count"
            run_sh = f"""
count=0
if [[ -f "{count_file}" ]]; then
  count="$(cat "{count_file}")"
fi
count=$((count + 1))
echo "$count" > "{count_file}"
if (( count == 1 )); then
  sleep 0.5
  exit 0
fi
while :; do
  sleep 0.2
done
"""
            _runner_dir, gh_log, state_file, env = self.make_harness(root, run_sh_body=run_sh)
            proc, log_path = self.start_runner(root, env, "--ttl", "30s", "--idle-timeout", "3s")
            try:
                exit_code = proc.wait(timeout=20)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertEqual(exit_code, 0, output)
            self.assertIn("Ephemeral job #1 finished.", output)
            self.assertIn("Idle timer reset", output)
            self.assertIn("Session ended due to idle timeout.", output)
            self.assertFalse(state_file.exists())
            self.assertIn("--body false", gh_log.read_text(encoding="utf-8"))

    def test_max_ttl_caps_continuous_jobs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _runner_dir, gh_log, state_file, env = self.make_harness(
                root,
                run_sh_body="sleep 0.3\nexit 0\n",
            )
            proc, log_path = self.start_runner(root, env, "--ttl", "2s", "--idle-timeout", "30s")
            try:
                exit_code = proc.wait(timeout=20)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertEqual(exit_code, 0, output)
            self.assertIn("Session ended due to max time limit.", output)
            self.assertFalse(state_file.exists())
            self.assertIn("--body false", gh_log.read_text(encoding="utf-8"))

    def test_live_usr1_updates_on_running_session(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, _gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "--ttl", "30s", "--idle-timeout", "30s")
            try:
                wait_for(
                    lambda: (
                        state_file.exists()
                        and read_state(state_file).get("CAFFEINATE_PID", "").isdigit()
                        and "Preparing ephemeral runner slot #1" in log_path.read_text(encoding="utf-8")
                    ),
                    message="Runner did not start caffeinate and slot #1",
                )
                initial = read_state(state_file)
                initial_deadline = int(initial["DEADLINE"])

                ext = self.run_cli(runner_dir, "extend", "10m", extra_env=env)
                self.assertEqual(ext.returncode, 0, ext.stderr)
                wait_for(
                    lambda: "Max deadline updated:" in log_path.read_text(encoding="utf-8"),
                    message="Live runner did not process extend USR1",
                )

                idle = self.run_cli(runner_dir, "set-idle", "15m", extra_env=env)
                self.assertEqual(idle.returncode, 0, idle.stderr)
                wait_for(
                    lambda: (
                        "Idle timeout updated: 15m 00s" in log_path.read_text(encoding="utf-8")
                        and read_state(state_file).get("IDLE_TIMEOUT") == "900"
                    ),
                    message="Live runner did not process set-idle USR1",
                )

                caff_off = self.run_cli(runner_dir, "caffeinate", "off", extra_env=env)
                self.assertEqual(caff_off.returncode, 0, caff_off.stderr)
                wait_for(
                    lambda: (
                        "Stopping caffeinate" in log_path.read_text(encoding="utf-8")
                        and read_state(state_file).get("CAFFEINATE_PID") == ""
                    ),
                    message="Live runner did not stop caffeinate and clear CAFFEINATE_PID on USR1",
                )

                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 600)
                self.assertEqual(state["IDLE_TIMEOUT"], "900")
                self.assertEqual(state["CAFFEINATE"], "0")
                self.assertEqual(state["CAFFEINATE_PID"], "")
                self.assertIsNone(proc.poll())

                stop_res = self.run_cli(runner_dir, "stop", "--now", extra_env=env)
                self.assertEqual(stop_res.returncode, 0, stop_res.stderr)
                proc.wait(timeout=15)
                self.assertFalse(state_file.exists())
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertNotIn("integer expression expected", output)
            self.assertNotIn("syntax error", output)

    def test_rapid_back_to_back_usr1_updates_do_not_clobber_state(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, _gh_log, state_file, env = self.make_harness(root)
            lock_dir = runner_dir / ".session.state.lock"
            proc, log_path = self.start_runner(root, env, "--ttl", "30s", "--idle-timeout", "30s")
            try:
                wait_for(
                    lambda: (
                        state_file.exists()
                        and read_state(state_file).get("CAFFEINATE_PID", "").isdigit()
                        and "Preparing ephemeral runner slot #1" in log_path.read_text(encoding="utf-8")
                    ),
                    message="Runner did not start caffeinate and slot #1",
                )
                initial = read_state(state_file)
                initial_deadline = int(initial["DEADLINE"])

                # Issue back-to-back updates without waiting for logs, including concurrent CLI writers.
                commands = [
                    ("extend", "10m"),
                    ("set-idle", "15m"),
                    ("caffeinate", "off"),
                ]
                for args in commands:
                    res = self.run_cli(runner_dir, *args, extra_env=env)
                    self.assertEqual(res.returncode, 0, res.stderr)

                concurrent = [
                    subprocess.Popen(
                        ["bash", str(SCRIPT), *args],
                        env=env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                    )
                    for args in (("extend", "5m"), ("set-idle", "20m"))
                ]
                for child in concurrent:
                    _out, err = child.communicate(timeout=10)
                    self.assertEqual(child.returncode, 0, err)

                res = self.run_cli(runner_dir, "caffeinate", "on", extra_env=env)
                self.assertEqual(res.returncode, 0, res.stderr)

                wait_for(
                    lambda: (
                        read_state(state_file).get("DEADLINE") == str(initial_deadline + 900)
                        and read_state(state_file).get("IDLE_TIMEOUT") == "1200"
                        and read_state(state_file).get("CAFFEINATE") == "1"
                        and read_state(state_file).get("CAFFEINATE_PID", "").isdigit()
                    ),
                    message="Live runner did not converge to final state after rapid USR1 updates",
                )
                self.assertFalse(lock_dir.exists())
                self.assertIsNone(proc.poll())

                stop_res = self.run_cli(runner_dir, "stop", "--now", extra_env=env)
                self.assertEqual(stop_res.returncode, 0, stop_res.stderr)
                proc.wait(timeout=15)
                self.assertFalse(state_file.exists())
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertNotIn("integer expression expected", output)
            self.assertNotIn("syntax error", output)

    def test_stale_state_lock_is_recovered(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_dir = Path(tmp)
            state_file = runner_dir / ".session.state"
            lock_dir = runner_dir / ".session.state.lock"
            dummy = subprocess.Popen(["sleep", "30"])
            dead = subprocess.Popen(["true"])
            dead.wait(timeout=5)
            try:
                now = int(time.time())
                initial_deadline = now + 600
                write_state(
                    state_file,
                    pid=dummy.pid,
                    started_at=now - 60,
                    deadline=initial_deadline,
                    caffeinate="0",
                    idle_timeout="0",
                    idle_since=str(now - 60),
                )
                lock_dir.mkdir()
                (lock_dir / "owner").write_text(f"{dead.pid}\n", encoding="utf-8")

                res = self.run_cli(runner_dir, "extend", "10m")
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(int(read_state(state_file)["DEADLINE"]), initial_deadline + 600)
                self.assertFalse(lock_dir.exists())
            finally:
                dummy.terminate()
                dummy.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
