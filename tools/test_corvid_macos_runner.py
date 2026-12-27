#!/usr/bin/env python3
"""Unit tests for tools/corvid-macos-runner single-writer control socket daemon."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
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
            [sys.executable, str(SCRIPT), *args],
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
        runner_dir: Path | None = None,
        run_sh_body: str = "while :; do sleep 0.2; done\n",
    ) -> tuple[Path, Path, Path, dict[str, str]]:
        target_runner_dir = runner_dir if runner_dir is not None else root / "runner"
        bin_dir = root / "bin"
        target_runner_dir.mkdir(parents=True, exist_ok=True)
        bin_dir.mkdir(exist_ok=True)
        gh_log = root / "gh.log"

        write_executable(
            bin_dir / "gh",
            f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "{gh_log}"
if [[ "${{1:-}}" == "api" ]]; then
  printf 'fake-token\\n'
elif [[ "${{1:-}}" == "variable" && "${{2:-}}" == "get" ]]; then
  printf 'true\\n'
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
            target_runner_dir / "config.sh",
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
            target_runner_dir / "run.sh",
            "#!/usr/bin/env bash\n" + run_sh_body,
        )

        env = dict(
            os.environ,
            PATH=f"{bin_dir}:{os.environ.get('PATH', '')}",
            CORVID_RUNNER_DIR=str(target_runner_dir),
            CORVID_RUNNER_SKIP_PREREQS="1",
            CORVID_RUNNER_POLL_INTERVAL="0.1",
            CORVID_CAFFEINATE_BIN=str(bin_dir / "caffeinate-stub"),
        )
        return target_runner_dir, gh_log, target_runner_dir / ".session.state", env

    def start_runner(
        self,
        root: Path,
        env: dict[str, str],
        *args: str,
    ) -> tuple[subprocess.Popen[str], Path]:
        log_path = root / f"runner-{time.monotonic_ns()}.log"
        log_file = log_path.open("w", encoding="utf-8")
        proc = subprocess.Popen(
            [sys.executable, str(SCRIPT), *args],
            env=env,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )
        log_file.close()
        return proc, log_path

    def wait_ready(self, state_file: Path, log_path: Path) -> dict[str, str]:
        wait_for(
            lambda: (
                state_file.exists()
                and read_state(state_file).get("SOCKET", "") != ""
                and Path(read_state(state_file)["SOCKET"]).exists()
                and "Preparing ephemeral runner slot #1" in log_path.read_text(encoding="utf-8")
            ),
            message="Runner did not initialize control socket and slot #1",
        )
        return read_state(state_file)

    def stop_runner_cleanly(
        self,
        runner_dir: Path,
        env: dict[str, str],
        proc: subprocess.Popen[str],
        state_file: Path,
    ) -> None:
        stop_res = self.run_cli(runner_dir, "stop", "--now", extra_env=env)
        self.assertEqual(stop_res.returncode, 0, stop_res.stderr)
        proc.wait(timeout=15)
        self.assertFalse(state_file.exists())

    def test_python_syntax_and_executable(self) -> None:
        compile_res = subprocess.run(
            [sys.executable, "-m", "py_compile", str(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(compile_res.returncode, 0, compile_res.stderr)
        self.assertTrue(os.access(SCRIPT, os.X_OK), "corvid-macos-runner must be executable")
        direct_res = subprocess.run(
            [str(SCRIPT), "--help"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(direct_res.returncode, 0, direct_res.stderr)
        self.assertIn("default max TTL: 60m", direct_res.stdout)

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

    def test_start_defaults_to_60m_ttl_and_no_idle_timeout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "start")
            try:
                state = self.wait_ready(state_file, log_path)
                started_at = int(state["STARTED_AT"])
                self.assertEqual(int(state["DEADLINE"]), started_at + 3600)
                self.assertEqual(state["IDLE_TIMEOUT"], "0")
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertTrue(state["CAFFEINATE_PID"].isdigit())
                sock_path = Path(state["SOCKET"])
                self.assertTrue(sock_path.exists())

                self.stop_runner_cleanly(runner_dir, env, proc, state_file)
                self.assertFalse(sock_path.exists())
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
                proc, log_path = self.start_runner(root, env, *args)
                try:
                    state = self.wait_ready(state_file, log_path)
                    started_at = int(state["STARTED_AT"])
                    if expected_ttl == 0:
                        self.assertEqual(int(state["DEADLINE"]), 0)
                    else:
                        self.assertEqual(int(state["DEADLINE"]), started_at + expected_ttl)
                    self.assertEqual(int(state["IDLE_TIMEOUT"]), expected_idle)
                    self.stop_runner_cleanly(runner_dir, env, proc, state_file)
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        proc.wait(timeout=10)

    def test_live_control_commands_are_synchronous(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, _gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "--ttl", "30m", "--idle-timeout", "30s")
            try:
                initial = self.wait_ready(state_file, log_path)
                initial_deadline = int(initial["DEADLINE"])
                caff_pid = initial["CAFFEINATE_PID"]
                self.assertTrue(caff_pid.isdigit())

                status = self.run_cli(runner_dir, "caffeinate", "status", extra_env=env)
                self.assertEqual(status.returncode, 0, status.stderr)
                self.assertIn(f"Caffeinate: active (PID {caff_pid}, -d -i)", status.stdout)

                ext = self.run_cli(runner_dir, "extend", "30m", extra_env=env)
                self.assertEqual(ext.returncode, 0, ext.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 1800)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertEqual(state["CAFFEINATE_PID"], caff_pid)

                shortened = self.run_cli(runner_dir, "shorten", "10m", extra_env=env)
                self.assertEqual(shortened.returncode, 0, shortened.stderr)
                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 1200)

                idle = self.run_cli(runner_dir, "set-idle", "15m", extra_env=env)
                self.assertEqual(idle.returncode, 0, idle.stderr)
                self.assertEqual(read_state(state_file)["IDLE_TIMEOUT"], "900")

                caff_off = self.run_cli(runner_dir, "caffeinate", "off", extra_env=env)
                self.assertEqual(caff_off.returncode, 0, caff_off.stderr)
                state = read_state(state_file)
                self.assertEqual(state["CAFFEINATE"], "0")
                self.assertEqual(state["CAFFEINATE_PID"], "")

                caff_on = self.run_cli(runner_dir, "caffeinate", "on", extra_env=env)
                self.assertEqual(caff_on.returncode, 0, caff_on.stderr)
                state = read_state(state_file)
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertTrue(state["CAFFEINATE_PID"].isdigit())

                reset = self.run_cli(runner_dir, "set-ttl", "45m", "--no-caffeinate", extra_env=env)
                self.assertEqual(reset.returncode, 0, reset.stderr)
                now = int(time.time())
                state = read_state(state_file)
                self.assertEqual(state["CAFFEINATE"], "0")
                self.assertEqual(state["CAFFEINATE_PID"], "")
                self.assertGreaterEqual(int(state["DEADLINE"]), now + 2690)
                self.assertLessEqual(int(state["DEADLINE"]), now + 2710)

                idle_off = self.run_cli(runner_dir, "set-idle", "0", extra_env=env)
                self.assertEqual(idle_off.returncode, 0, idle_off.stderr)
                self.assertEqual(read_state(state_file)["IDLE_TIMEOUT"], "0")

                self.assertIsNone(proc.poll())
                graceful_stop = self.run_cli(runner_dir, "stop", extra_env=env)
                self.assertEqual(graceful_stop.returncode, 0, graceful_stop.stderr)
                exit_code = proc.wait(timeout=15)
                self.assertEqual(exit_code, 0, log_path.read_text(encoding="utf-8"))
                self.assertFalse(state_file.exists())
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            output = log_path.read_text(encoding="utf-8")
            self.assertIn("Max deadline updated:", output)
            self.assertIn("Idle timeout updated: 15m 00s", output)
            self.assertIn("Stopping caffeinate", output)

    def test_concurrent_control_updates_never_clobber_state(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, _gh_log, state_file, env = self.make_harness(root)
            proc, log_path = self.start_runner(root, env, "--ttl", "30m", "--idle-timeout", "30s")
            try:
                initial = self.wait_ready(state_file, log_path)
                initial_deadline = int(initial["DEADLINE"])

                concurrent_cmds = [
                    ("extend", "10m"),
                    ("extend", "5m"),
                    ("set-idle", "20m"),
                    ("caffeinate", "off"),
                ]
                children = [
                    subprocess.Popen(
                        [sys.executable, str(SCRIPT), *args],
                        env=env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                    )
                    for args in concurrent_cmds
                ]
                for child in children:
                    _out, err = child.communicate(timeout=10)
                    self.assertEqual(child.returncode, 0, err)

                caff_on = self.run_cli(runner_dir, "caffeinate", "on", extra_env=env)
                self.assertEqual(caff_on.returncode, 0, caff_on.stderr)

                state = read_state(state_file)
                self.assertEqual(int(state["DEADLINE"]), initial_deadline + 900)
                self.assertEqual(state["IDLE_TIMEOUT"], "1200")
                self.assertEqual(state["CAFFEINATE"], "1")
                self.assertTrue(state["CAFFEINATE_PID"].isdigit())

                self.stop_runner_cleanly(runner_dir, env, proc, state_file)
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

    def test_stale_state_and_socket_pruned_on_status_and_start(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            runner_dir, _gh_log, state_file, env = self.make_harness(root)
            dead = subprocess.Popen([sys.executable, "-c", "pass"])
            dead.wait(timeout=5)
            stale_sock = runner_dir / ".control.sock"
            stale_sock.write_text("", encoding="utf-8")
            now = int(time.time())
            state_file.write_text(
                "\n".join(
                    [
                        f"PID={dead.pid}",
                        f"STARTED_AT={now - 30}",
                        f"DEADLINE={now + 600}",
                        "CAFFEINATE=0",
                        "CAFFEINATE_PID=",
                        "IDLE_TIMEOUT=0",
                        f"IDLE_SINCE={now - 30}",
                        f"SOCKET={stale_sock}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            status = self.run_cli(runner_dir, "status", extra_env=env)
            self.assertEqual(status.returncode, 0, status.stderr)
            self.assertIn("pruned stale session state", status.stdout)
            self.assertFalse(state_file.exists())
            self.assertFalse(stale_sock.exists())

            # Starting after stale cleanup succeeds cleanly.
            proc, log_path = self.start_runner(root, env, "--ttl", "10m")
            try:
                self.wait_ready(state_file, log_path)
                self.stop_runner_cleanly(runner_dir, env, proc, state_file)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)

    def test_long_runner_dir_uses_fallback_socket_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            long_dir = root / ("a" * 55) / ("b" * 55)
            runner_dir, _gh_log, state_file, env = self.make_harness(root, runner_dir=long_dir)
            proc, log_path = self.start_runner(root, env, "--ttl", "10m")
            try:
                state = self.wait_ready(state_file, log_path)
                sock_path = Path(state["SOCKET"])
                self.assertNotEqual(sock_path.parent, runner_dir)
                self.assertLess(len(str(sock_path).encode("utf-8")), 100)
                ext = self.run_cli(runner_dir, "extend", "5m", extra_env=env)
                self.assertEqual(ext.returncode, 0, ext.stderr)
                self.stop_runner_cleanly(runner_dir, env, proc, state_file)
                self.assertFalse(sock_path.exists())
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)


if __name__ == "__main__":
    unittest.main()
