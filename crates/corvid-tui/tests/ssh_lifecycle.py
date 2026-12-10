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

from companion_fixture import Companion, fields
from input_latency import measure_input
from interactive import OuterTerminal, stop, verify_osc_agent_notifications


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


def check_control(ssh, command, schema):
    identity = subprocess.check_output([*command, "control", "host"], text=True)
    fields = dict(line.split("=", 1) for line in identity.splitlines())
    greeting = (
        'protocol_major: 1 request_id: "hello" '
        'hello { controller_id: "ssh-fixture" supported_major_versions: 1 }'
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
    greeting = (
        'protocol_major: 1 request_id: "hello" '
        'hello { supported_major_versions: 1 required_capabilities: "workspace.directory.v1" }'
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


def setup_companion_ssh(ssh, command, directory, *, relay_pids=None):
    # The test key accepts exactly the production relay command and maps it to
    # this fixture's isolated executable and runtime directory.
    gate = directory / "relay"
    blocked = directory / "relay-offline"
    relay = [*map(os.fspath, command), "control", "--stdio"]
    track_relay = ""
    if relay_pids is not None:
        track_relay = f'printf "%s\\n" "$$" >> {shlex.quote(str(relay_pids))}\n'
    gate.write_text(
        '#!/bin/sh\n[ "$SSH_ORIGINAL_COMMAND" = "corvid control --stdio" ] || exit 1\n'
        f'[ ! -e {shlex.quote(str(blocked))} ] || exit 1\n'
        f"{track_relay}exec {shlex.join(relay)}\n"
    )
    gate.chmod(0o700)
    public = key(directory / "companion-key").read_text().strip()
    with (directory / "client.pub").open("a") as authorized:
        authorized.write(f'restrict,command="{shlex.quote(str(gate))}" {public}\n')

    alias = "corvid-fixture"
    account = ssh[-1].split("@", 1)[0]
    config = directory / "ssh_config"
    config.write_text(f"""Host {alias}
    HostName 127.0.0.1
    Port {ssh[ssh.index('-p') + 1]}
    User {account}
    IdentitiesOnly yes
    IdentityFile {directory / 'companion-key'}
    GlobalKnownHostsFile /dev/null
    UserKnownHostsFile {directory / 'known_hosts'}
""")
    attempts = directory / "control-pids"
    executable = directory / "ssh"
    executable.write_text(
        f'#!/bin/sh\nprintf "%s\\n" "$$" >> {shlex.quote(str(attempts))}\n'
        f'exec /usr/bin/ssh -F {shlex.quote(str(config))} "$@"\n'
    )
    executable.chmod(0o700)
    environment = dict(os.environ, PATH=f"{directory}:{os.environ['PATH']}")
    companion = Companion(command, directory, alias, environment)
    return companion, attempts, blocked


def check_companion_ssh(ssh, command, directory):
    companion, attempts, blocked = setup_companion_ssh(ssh, command, directory)
    try:
        first = companion.start()["header"]
        assert first["host_id"] == companion.host
        assert first["controller_id"] == companion.controller
        initial_attempts = attempts.read_text()
        control_pid, = [int(line) for line in initial_attempts.splitlines()]
        row, = companion.run("hosts", env=companion.env).stdout.splitlines()
        ready = fields(row)
        endpoint = {"host_id": companion.host, "endpoint": "ssh", "ssh_alias": "corvid-fixture"}
        assert int(ready.pop("remote_sequence")) >= int(first["remote_sequence"])
        assert ready == endpoint | {
            "connection": "Ready", "remote_epoch": first["remote_epoch"],
        }, ready
        assert attempts.read_text() == initial_attempts

        blocked.touch()
        os.kill(control_pid, signal.SIGKILL)
        deadline = time.monotonic() + 8
        while True:
            row, = companion.run("hosts").stdout.splitlines()
            offline = fields(row)
            if offline["connection"] == "Offline":
                break
            assert time.monotonic() < deadline, offline
            time.sleep(0.02)
        assert offline == endpoint | {"connection": "Offline", "issue": "ConnectionRequired"}, offline
        blocked.unlink()

        second = companion.wait(
            lambda view: view["header"]["connection"] == "Ready"
            and view["header"].get("control_capture") != first["control_capture"]
        )["header"]
        assert second["remote_epoch"] == first["remote_epoch"]
        assert second["companion_epoch"] == first["companion_epoch"]
        stale = companion.run(
            "unpair", "--binding", f"{first['control_capture']}/{uuid.uuid4()}/1", check=False,
        )
        assert stale.returncode != 0 and "StaleBinding" in stale.stderr

        # A sustained outage pauses background SSH even after the server returns.
        blocked.touch()
        os.kill(int(attempts.read_text().splitlines()[-1]), signal.SIGKILL)
        deadline = time.monotonic() + 75
        while True:
            offline = fields(companion.run("hosts").stdout.strip())
            if offline.get("issue") == "SshRetryExhausted":
                break
            assert time.monotonic() < deadline, offline
            time.sleep(0.2)
        assert offline["connection"] == "Offline", offline
        paused = attempts.read_text()
        blocked.unlink()
        time.sleep(3)
        assert attempts.read_text() == paused

        companion.run("reconnect")
        resumed = companion.wait(
            lambda view: view["header"]["connection"] == "Ready"
        )["header"]
        assert resumed["remote_epoch"] == first["remote_epoch"]
        assert resumed["companion_epoch"] == first["companion_epoch"]
        assert len(attempts.read_text().splitlines()) == len(paused.splitlines()) + 1
    finally:
        companion.close()

    check_managed_companion_ssh(companion, command, directory, first["remote_epoch"])


def check_managed_companion_ssh(companion, command, directory, epoch):
    # Reopen the saved alias after removing Corvid from the remote command PATH.
    # Keep the daemon and its epoch alive behind a Desktop-managed installation.
    home = directory / "managed-home"
    home.mkdir(mode=0o700)
    install = home / ".corvid"
    install.mkdir(mode=0o700)
    binary = install / "corvid"
    shutil.copyfile(command[0], binary)
    binary.chmod(0o700)
    path = directory / "managed-path"
    path.mkdir(mode=0o700)
    for name in ("sh", "id", "stat"):
        (path / name).symlink_to(shutil.which(name))

    endpoint_dir = Path(__file__).resolve().parents[2] / "corvid-client/src/endpoint"
    script_text = (
        (endpoint_dir / "bootstrap_linux.sh").read_text()
        + (endpoint_dir / "bootstrap_common.sh").read_text()
    )
    quoted = script_text.replace("'", "'\\''")
    auto_relay = f"sh -c '{quoted}' corvid-ssh auto control --stdio"
    environment = shlex.join([
        f"HOME={home}", f"PATH={path}", f"CORVID_RUNTIME_DIR={command[2]}",
    ])
    gate = directory / "relay"
    gate.write_text(
        '#!/bin/sh\ncase "$SSH_ORIGINAL_COMMAND" in\n'
        "  'corvid control --stdio') printf 'corvid: not found\\n' >&2; exit 127 ;;\n"
        "  'uname -s') exec uname -s ;;\n"
        f'  {shlex.quote(auto_relay)}) exec env {environment} /bin/sh -c "$SSH_ORIGINAL_COMMAND" ;;\n'
        "  *) exit 1 ;;\nesac\n"
    )

    try:
        ready = companion.start()["header"]
        assert ready["host_id"] == companion.host
        assert ready["controller_id"] == companion.controller
        assert ready["remote_epoch"] == epoch
    finally:
        companion.close()

    # Also verify unified daemon-bin/<version>/<target>/corvidd resolution.
    import platform as py_platform
    target = f"{py_platform.machine()}-unknown-linux-musl"
    xdg_state = directory / "managed-state"
    store_dir = xdg_state / "corvid" / "daemon-bin" / "0.1.0" / target
    store_dir.mkdir(parents=True, mode=0o700)
    for d in (xdg_state, xdg_state / "corvid", xdg_state / "corvid" / "daemon-bin",
              xdg_state / "corvid" / "daemon-bin" / "0.1.0", store_dir):
        d.chmod(0o700)
    store_bin = store_dir / "corvidd"
    shutil.copyfile(command[0], store_bin)
    store_bin.chmod(0o700)
    (path / "uname").symlink_to(shutil.which("uname"))
    binary.unlink()
    environment = shlex.join([
        f"HOME={home}", f"XDG_STATE_HOME={xdg_state}", f"PATH={path}",
        f"CORVID_RUNTIME_DIR={command[2]}",
    ])
    gate.write_text(
        '#!/bin/sh\ncase "$SSH_ORIGINAL_COMMAND" in\n'
        "  'corvid control --stdio') printf 'corvid: not found\\n' >&2; exit 127 ;;\n"
        "  'uname -s') exec uname -s ;;\n"
        f'  {shlex.quote(auto_relay)}) exec env {environment} /bin/sh -c "$SSH_ORIGINAL_COMMAND" ;;\n'
        "  *) exit 1 ;;\nesac\n"
    )
    try:
        ready = companion.start()["header"]
        assert ready["host_id"] == companion.host
        assert ready["controller_id"] == companion.controller
        assert ready["remote_epoch"] == epoch
    finally:
        companion.close()


def check_working_ssh(ssh, command, directory):
    state = directory / "monitor-state"
    runtime_dir = tempfile.TemporaryDirectory(prefix="cvm-", dir=Path.home())
    runtime = Path(runtime_dir.name)
    state.mkdir(mode=0o700)
    environment = ["env", "CORVID_AGENT_MONITOR=1", f"XDG_STATE_HOME={state}",
                   f"XDG_RUNTIME_DIR={runtime}"]
    monitored = [*environment, *command]
    host = fields(subprocess.check_output([*command, "control", "host"], text=True))["host_id"]
    scope = state / "corvid/companion/slot-board" / host.replace("-", "")
    try:
        check_monitored_ssh(ssh, monitored, directory, scope, command)
    finally:
        record = scope / "monitor/connection.json"
        if record.exists():
            address = json.loads(record.read_text())["address"]
            subprocess.run([*command, "companion", "--socket-dir", address, "stop"],
                           capture_output=True, check=True, timeout=8)
        runtime_dir.cleanup()


def check_monitored_ssh(ssh, command, directory, scope, local):
    fixture = Path(__file__).with_name("interactive.py").resolve()
    progress = directory / "progress"
    attach = [*command, "attach"]
    start = [*attach, "--", sys.executable, str(fixture), "--child", str(progress)]
    with OuterTerminal([*ssh, "-tt", shlex.join(start)]) as first:
        ready = first.expect(rb"PID=(\d+) TICK=\d+ SIZE=80x23")
        pid = ready[1]
        first.send(b"a")
        first.expect("한글 e\u0301".encode())
        deadline = time.monotonic() + 8
        record_path = scope / "monitor/connection.json"
        while not record_path.exists():
            assert time.monotonic() < deadline, "TUI did not configure its agent monitor"
            time.sleep(0.02)
        record = json.loads(record_path.read_text())
        reader = [*local, "companion", "--socket-dir", record["address"], "slots"]
        while True:
            reply = subprocess.run(reader, text=True, capture_output=True, timeout=3)
            initial = fields(reply.stdout.splitlines()[0]) if reply.returncode == 0 else {}
            if initial.get("connection") == "Ready":
                break
            assert time.monotonic() < deadline, (initial, reply.stderr)
            time.sleep(0.02)
        assert first.process.poll() is None
        progress_during_disconnect(progress)
        first.send(b"\x1dd")
        first.wait(0)
    progress_during_disconnect(progress)
    later = fields(subprocess.check_output(reader, text=True).splitlines()[0])
    assert later["connection"] == "Ready", later
    assert later["companion_epoch"] == initial["companion_epoch"]
    assert later["controller_id"] == initial["controller_id"]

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
        third.wait(7)
    final = fields(subprocess.check_output(reader, text=True).splitlines()[0])
    assert final["companion_epoch"] == initial["companion_epoch"]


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
                check_companion_ssh(ssh, command, directory)
                verify_osc_agent_notifications(command[0], directory, ssh)
                if measure_keys:
                    measure_input(ssh, command, directory)
                assert unit_pid(unit) == pid
            finally:
                stop(server)
        finally:
            subprocess.run(["systemctl", "--user", "stop", unit], check=True, timeout=12)
    print("OpenSSH lifecycle, companion resync, same-PTY reattach, and agent response bells verified.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--measure-input", action="store_true", help="also measure local and SSH key delivery")
    args = parser.parse_args()
    run(args.binary, measure_keys=args.measure_input)
