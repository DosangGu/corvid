"""Exercise Corvid in an isolated loopback SSH server and transient user service."""

import argparse
import json
import os
from pathlib import Path
import pwd
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid

COMMON_DIR = Path(__file__).resolve().parents[1] / "common"
if str(COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(COMMON_DIR))

from pty_latency import measure_input
from pty_interactive import OuterTerminal, stop, verify_osc_agent_notifications


def fields(text):
    return dict(part.split("=", 1) for part in text.split() if "=" in part)


def key(path):
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path], check=True)
    return path.with_suffix(".pub")


def port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def start_ssh(directory):
    account = pwd.getpwuid(os.getuid()).pw_name
    host_key = directory / "host"
    client_key = directory / "client"
    host_pub = key(host_key)
    authorized = key(client_key)
    listen = port()

    config = directory / "sshd_config"
    config.write_text(
        f"""Port {listen}
ListenAddress 127.0.0.1
HostKey {host_key}
AuthorizedKeysFile {authorized}
PidFile {directory / "sshd.pid"}
AllowUsers {account}
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
LogLevel ERROR
"""
    )
    known_hosts = directory / "known_hosts"
    public = host_pub.read_text().strip()
    known_hosts.write_text(f"[127.0.0.1]:{listen} {public}\n")
    server = subprocess.Popen([shutil.which("sshd") or "/usr/sbin/sshd", "-D", "-e", "-f", config])
    ssh = [
        "ssh", "-F", "/dev/null", "-p", str(listen), "-i", str(client_key),
        "-o", "BatchMode=yes", "-o", "ConnectTimeout=2", "-o", "IdentitiesOnly=yes",
        "-o", "ForwardAgent=no", "-o", "StrictHostKeyChecking=yes",
        "-o", "GlobalKnownHostsFile=/dev/null", "-o", f"UserKnownHostsFile={known_hosts}",
        f"{account}@127.0.0.1",
    ]
    return server, ssh


def check_ssh(server, ssh):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        assert server.poll() is None, "loopback sshd exited"
        probe = subprocess.run([*ssh, "-T", "true"], capture_output=True, timeout=3)
        if probe.returncode == 0:
            return
        time.sleep(0.05)
    raise AssertionError(probe.stderr.decode(errors="replace"))


def transcode(schema, operation, payload):
    return subprocess.run(
        ["protoc", "-I", schema.parent, f"--{operation}=corvid.protocol.v1.Envelope", schema.name],
        input=payload, capture_output=True, check=True, timeout=3,
    ).stdout


def relay_exchange(ssh, command, schema, payloads, relay=("control", "--stdio")):
    frames = [b"CRV1"]
    for payload in payloads:
        frames.append(struct.pack(">IB", len(payload) + 1, 1) + payload)
    result = subprocess.run(
        [*ssh, "-T", shlex.join([*command, *relay])],
        input=b"".join(frames), capture_output=True, timeout=8,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout[:4] == b"CRV1", result.stdout[:16]
    replies = []
    remaining = result.stdout[4:]
    while remaining:
        length, kind = struct.unpack(">IB", remaining[:5])
        assert kind == 1 and 1 <= length <= 256 * 1024 and len(remaining) >= length + 4
        replies.append(transcode(schema, "decode", remaining[5:4 + length]))
        remaining = remaining[4 + length:]
    return replies


def client_version(command):
    return subprocess.check_output([command[0], "--version"], text=True).strip().split()[-1]


def check_control(ssh, command, schema):
    identity = subprocess.check_output([*command, "control", "host"], text=True)
    fields = dict(line.split("=", 1) for line in identity.splitlines())
    version = json.dumps(client_version(command))
    greeting = (
        'protocol_major: 1 request_id: "hello" '
        f'hello {{ controller_id: "ssh-fixture" supported_major_versions: 1 client_version: {version} }}'
    )
    scope = f'protocol_major: 1 host_id: "{fields["host_id"]}" server_epoch: "{fields["server_epoch"]}"'
    host = f'{scope} request_id: "host" get_host {{}}'
    status = f'{scope} request_id: "status" get_connection_status {{}}'
    payloads = [transcode(schema, "encode", message.encode()) for message in (greeting, host, status)]
    replies = relay_exchange(ssh, command, schema, payloads)
    assert len(replies) == 3 and b"hello_result {" in replies[0] and b"host_info {" in replies[1]
    assert fields["host_id"].encode() in replies[1]
    assert fields["server_epoch"].encode() in replies[1]
    assert b"connection_status {" in replies[2]


def check_workspace_directories(ssh, command, schema, directory):
    (directory / "project folder").mkdir()
    identity = subprocess.check_output([*command, "control", "host"], text=True)
    fields = dict(line.split("=", 1) for line in identity.splitlines())
    version = json.dumps(client_version(command))
    greeting = (
        'protocol_major: 1 request_id: "hello" '
        f'hello {{ supported_major_versions: 1 client_version: {version} }}'
    )
    prefix = json.dumps(str(directory / "project"))
    lookup = (
        f'protocol_major: 1 host_id: "{fields["host_id"]}" server_epoch: "{fields["server_epoch"]}" '
        f'request_id: "folders" browse_directories {{ path: {prefix} complete: true }}'
    )
    payloads = [transcode(schema, "encode", message.encode()) for message in (greeting, lookup)]
    replies = relay_exchange(ssh, command, schema, payloads, ("terminal-relay",))
    assert len(replies) == 2 and b"hello_result {" in replies[0], replies
    assert b"directory_listing {" in replies[1] and b'name: "project folder"' in replies[1], replies


def progress_during_disconnect(progress):
    before = len(progress.read_text().splitlines())
    time.sleep(0.35)
    assert len(progress.read_text().splitlines()) > before


def check_working_ssh(ssh, command, directory):
    runtime_dir = tempfile.TemporaryDirectory(prefix="cvm-", dir=Path.home())
    runtime = Path(runtime_dir.name)
    monitored = ["env", f"XDG_RUNTIME_DIR={runtime}", *command]
    try:
        check_monitored_ssh(ssh, monitored, directory, command)
    finally:
        runtime_dir.cleanup()


def check_monitored_ssh(ssh, command, directory, local):
    fixture = (COMMON_DIR / "pty_interactive.py").resolve()
    progress = directory / "progress"
    attach = [*command, "attach"]
    start = [*attach, "--", sys.executable, str(fixture), "--child", str(progress)]
    initial = fields(subprocess.check_output([*local, "control", "host"], text=True))
    with OuterTerminal([*ssh, "-tt", shlex.join(start)]) as first:
        ready = first.expect(rb"PID=(\d+) TICK=\d+ SIZE=80x23")
        pid = ready[1]
        first.send(b"a")
        first.expect("한글 e\u0301".encode())
        assert first.process.poll() is None
        progress_during_disconnect(progress)
        first.send(b"\x1dd")
        first.wait(0)
    progress_during_disconnect(progress)
    later = fields(subprocess.check_output([*local, "control", "host"], text=True))
    assert later["host_id"] == initial["host_id"]
    assert later["server_epoch"] == initial["server_epoch"]

    remote = [*ssh, "-tt", shlex.join(attach)]
    with OuterTerminal(remote) as second:
        assert second.expect(rb"PID=(\d+) TICK=\d+ SIZE=80x23")[1] == pid
        second.process.kill()
        second.process.wait(timeout=3)
    progress_during_disconnect(progress)

    with OuterTerminal(remote) as third:
        assert third.expect(rb"PID=(\d+) TICK=\d+ SIZE=80x23")[1] == pid
        third.expect("한글 e\u0301".encode())
        third.send(b"q")
        third.expect(b"TERMINAL-EXIT")
        third.expect(rb"Exited \(7\)")
        third.send(b"\x1dpx")
        third.wait(0)
    final = fields(subprocess.check_output([*local, "control", "host"], text=True))
    assert final["server_epoch"] == initial["server_epoch"]


def unit_pid(unit):
    return int(subprocess.check_output(
        ["systemctl", "--user", "show", unit, "-p", "MainPID", "--value"],
        text=True,
    ).strip())


def wait_for_unit(command):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        result = subprocess.run([*command, "control", "ping"], capture_output=True, timeout=2)
        if result.returncode == 0:
            return
        time.sleep(0.05)
    raise AssertionError("Corvid user service did not become ready")


def run(binary, *, measure_keys=False):
    os.environ["TERM"] = "xterm-256color"
    root = Path(__file__).resolve().parents[3]
    schema = root / "crates/corvid-protocol/proto/corvid.proto"
    with tempfile.TemporaryDirectory(prefix="corvid-ssh-", dir=root) as temporary:
        directory = Path(temporary)
        command = [str(Path(binary).resolve()), "--runtime-dir", str(directory / "runtime")]
        unit = f"corvid-fixture-{uuid.uuid4().hex}.service"
        subprocess.run(
            ["systemd-run", "--user", "--quiet", "--collect", f"--unit={unit}",
             "--property=Type=exec", "--property=KillMode=control-group",
             *command, "daemon", "--state-dir", directory / "state"],
            check=True, timeout=10,
        )
        try:
            wait_for_unit(command)
            pid = unit_pid(unit)
            assert pid > 0
            server, ssh = start_ssh(directory)
            try:
                check_ssh(server, ssh)
                check_control(ssh, command, schema)
                check_workspace_directories(ssh, command, schema, directory)
                check_working_ssh(ssh, command, directory)
                verify_osc_agent_notifications(command[0], directory, ssh)
                if measure_keys:
                    measure_input(ssh, command, directory)
                assert unit_pid(unit) == pid
            finally:
                stop(server)
        finally:
            subprocess.run(["systemctl", "--user", "stop", unit], check=True, timeout=12)
    print("OpenSSH lifecycle, same-PTY reattach, and agent response bells verified.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--measure-input", action="store_true", help="also measure local and SSH key delivery")
    args = parser.parse_args()
    run(args.binary, measure_keys=args.measure_input)
