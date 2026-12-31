#!/usr/bin/env python3
"""Offline engine CLI and Modal transport for CLI copy tests.

Only the final guest Python program runs. Inspect and lifecycle operations use
synthetic state. Neither container commands nor a provider SDK are invoked.
"""

import gzip
import json
import os
from pathlib import Path
import pwd
import select
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import traceback


ROOT = Path(__file__).resolve().parent
ENGINE = (ROOT / "engine").read_text()
FAULT = (ROOT / "fault").read_text() if (ROOT / "fault").exists() else ""


def event(kind, **fields):
    with (ROOT / "events").open("a") as log:
        log.write(json.dumps(dict(kind=kind, **fields)) + "\n")


def filter_packet(source):
    header = source.read(4)
    if len(header) != 4:
        raise BrokenPipeError
    size, = struct.unpack(">I", header)
    assert size <= 4092
    data = source.read(size)
    if len(data) != size:
        raise BrokenPipeError
    return header + data


def filtered_guest(argv, source, packet):
    # Count the prelude for Modal without waiting for EOF. Keep the second
    # pipe open for the codec and pass through cancellation from the caller.
    if FAULT == "ignore-filters":
        packet = struct.pack(">I", 0)
    reader, writer = os.pipe()
    done = threading.Event()

    def forward():
        with os.fdopen(writer, "wb", buffering=0) as out:
            try:
                if FAULT == "fragment-packet":
                    out.write(packet[:2])
                    time.sleep(0.05)
                    out.write(packet[2:5])
                    time.sleep(0.05)
                    out.write(packet[5:])
                else:
                    out.write(packet)
                while not done.is_set():
                    if select.select([source], [], [], 0.01)[0]:
                        return
            except BrokenPipeError:
                return

    relay = threading.Thread(target=forward)
    relay.start()
    try:
        with os.fdopen(reader, "rb") as pipe:
            return subprocess.run(argv, stdin=pipe, capture_output=True, timeout=15)
    finally:
        done.set()
        relay.join()


def guest(argv, source, dest, diagnostics):
    # Stand in for the final exec, never interpret a path or a gateway wrapper.
    assert argv[:5] == ["python3", "-I", "-B", "-S", "-c"]
    operation, path, basename, encoding = argv[6:]
    assert operation in ("send", "send-filtered", "receive") and encoding in ("gzip", "none")
    assert Path(path).is_absolute() and Path(path).is_relative_to(ROOT / "guest")
    assert not any(stream.isatty() for stream in (source, dest, diagnostics))
    direct = not FAULT and ENGINE != "modal"
    packet = b""
    if (operation == "send-filtered" and not direct
            and FAULT not in ("stall", "bad-header", "python-missing", "early-exit")):
        packet = filter_packet(source)
    event("guest", operation=operation, path=path, basename=basename, encoding=encoding,
          **({"stdin_bytes": len(packet)} if packet else {}))
    if direct:
        # The guest receives the original pipes connected to the Rust codecs.
        os.execvp(argv[0], argv)
    if FAULT == "early-exit":
        return 23, 0, 0, 0, False
    if FAULT == "python-missing":
        source.close()
        dest.close()
        # Simulate an engine that closes pipes before returning the status.
        time.sleep(0.2)
        return 127, 0, 0, 0, False
    if FAULT in ("stall", "bad-header"):
        dest.write(b"bogus")
        dest.flush()
        time.sleep(15 if FAULT == "stall" else 0.2)
        return 1, 0, 5, 0, False

    # Capture only these small synthetic transfers for fault injection and
    # Modal's byte counters. Keep the sender's cancellation channel open.
    upload = operation == "receive"
    if FAULT == "slow-upload":
        assert ENGINE == "modal" and upload
        # The local producer has filled the pipe and cannot reach EOF yet.
        # Simulate the source changing while a write is in flight.
        assert source.peek(1)
        (ROOT / "host/moving").write_bytes(b"")
    data = source.read() if upload else None
    if FAULT == "slow-upload":
        time.sleep(2.5)
    if packet:
        result = filtered_guest(argv, source, packet)
    else:
        result = subprocess.run(
            argv, input=data, stdin=None if upload else source,
            capture_output=True, timeout=15,
        )
    output = result.stdout
    if result.returncode == 0:
        wire = data if upload else output
        assert wire.startswith(b"\x1f\x8b" if encoding == "gzip" else b"AWCP1")
        if upload:
            assert len(output) == 32
    if FAULT == "corrupt":
        output = output[:-1] + bytes([output[-1] ^ 1])
    if FAULT == "trailing":
        output += b"unexpected"
    if FAULT == "second-member":
        output += gzip.compress(b"")
    if FAULT == "short":
        output = output[:-1]
    stderr = result.stderr
    if FAULT == "late-exit":
        # More than a pipe buffer, including untrusted terminal controls.
        stderr += b"guest-canary\x1b[31m" * 16384
    diagnostics.write(stderr)
    diagnostics.close()
    dest.write(output)
    dest.close()
    if FAULT == "pause":
        (ROOT / f"sent-{operation}").touch()
        while not (ROOT / f"release-{operation}").exists():
            time.sleep(0.01)
    code = 23 if FAULT == "late-exit" else result.returncode
    return code, len(data or packet), len(output), len(stderr), upload


def container(args):
    apple = ENGINE == "apple_container"
    if ENGINE == "colima":
        assert os.environ["DOCKER_HOST"].endswith("/.colima/default/docker.sock")
    if apple and args[:1] == ["system"]:
        print(json.dumps({"version": "1.1.0", "status": "running"}))
        return 0
    if args[0] in ("stop", "rm"):
        event(args[0])
        (ROOT / args[0]).touch()
        return 0
    inspect = ["inspect"] if apple else ["container", "inspect"]
    if args[:len(inspect)] == inspect:
        name = (ROOT / "name").read_text()
        event("inspect")
        if (ROOT / "rm").exists():
            print("[]")
            print(f"Error response from daemon: No such container: {args[-1]}", file=sys.stderr)
            return 1
        running = not (ROOT / "stop").exists()
        labels = {
            "io.aw-gateway.gateway": "true",
            "io.aw-gateway.user": pwd.getpwuid(os.getuid()).pw_name,
            "io.aw-gateway.uid": str(os.getuid()),
            "io.aw-gateway.container_id": name,
            "io.aw-gateway.target": "box",
            "io.aw-gateway.access": "runtime_exec",
        }
        if name != "copy-box":
            labels["io.aw-gateway.session_id"] = "job"
        if apple:
            obj = dict(configuration=dict(id=name, labels=labels), status="running", pid=123)
        else:
            obj = dict(Id="instance", Name=name, Config=dict(Labels=labels),
                       State=dict(Running=running, Pid=123 if running else 0))
        print(json.dumps([obj]))
        return 0
    assert args[0] == "exec", args[0]
    if "aw-gateway-exec" in args:
        index = args.index("aw-gateway-exec")
        prefix = args[:index]
        command = args[index + 3:]
        if command[:2] == ["/usr/bin/bash", "-lc"]:
            # SSH passthrough is a shell command in the guest. Record it
            # without invoking a shell or interpreting any arguments.
            event("passthrough", command=command[2], stdin=len(sys.stdin.buffer.read()))
            return 0
        assert ("--interactive" if apple else "-i") in prefix
        assert not {"--tty", "-t", "-it", "-ti"}.intersection(prefix)
        assert "--user" in prefix
        code, *_ = guest(command, sys.stdin.buffer, sys.stdout.buffer, sys.stderr.buffer)
        return code
    # The normal foreground runner may inspect or remove process markers.
    for action in ("marker-list", "marker-sweep", "exec-rm", "exec-cleanup"):
        if "aw-gateway-" + action in args:
            event(action)
            return 0
    raise AssertionError("unexpected engine exec")


def modal():
    def fd(name):
        return int(os.environ[f"AW_MODAL_{name}_FD"])

    control = socket.socket(fileno=fd("CONTROL"))
    reader = control.makefile("rb")

    def receive():
        size = struct.unpack(">I", reader.read(4))[0]
        return json.loads(reader.read(size))

    hello = receive()
    assert hello["version"] == 1 and hello["type"] == "hello" and hello["body"] == {}
    sandbox = "sb-" + hello["generation"]

    def send(kind, **body):
        encoded = json.dumps(dict(hello, type=kind, body=body)).encode()
        control.sendall(struct.pack(">I", len(encoded)) + encoded)

    send("hello", helper="3", sdk="1.7.1")
    request = receive()
    operation, body = request["type"], request["body"]
    if operation == "create":
        assert set(body) == {"app", "app_id", "image", "resources", "workdir", "timeout", "idle_timeout", "block_network"}
        assert type(body["block_network"]) is bool
        event(operation, resources=body["resources"])
    else:
        assert body["sandbox_id"] == sandbox
        event(operation)
    if operation in ("create", "exec"):
        send("prepared")
        assert receive()["type"] == "authorize"
        if operation == "create":
            send("created", sandbox_id=sandbox)
        else:
            send("exec_started", process_id="ex-" + hello["operation_id"])
        assert receive()["type"] == "recorded"
    if operation == "exec":
        assert set(body) == {"sandbox_id", "argv", "env", "cwd"} and body["env"] == {}
        with (os.fdopen(fd("STDIN"), "rb") as source,
              os.fdopen(fd("STDOUT"), "wb") as dest,
              os.fdopen(fd("STDERR"), "wb") as diagnostics):
            if body["argv"] in (["build"], ["build-fail"]):
                # Synthetic build for the resource-selection workflow. The
                # only guest subprocess this fixture executes is the codec.
                assert source.read() == b""
                code = 7 if body["argv"] == ["build-fail"] else 0
                if code == 0:
                    Path("src/output").write_bytes(b"built:" + Path("src/input").read_bytes())
                received, sent, errors, eof = 0, 0, 0, True
            else:
                code, received, sent, errors, eof = guest(body["argv"], source, dest, diagnostics)
        send("complete", exit_code=code, stdin_bytes=received, stdout_bytes=sent,
             stderr_bytes=errors, stdin_eof=eof, stdout_eof=True, stderr_eof=True)
        return
    assert operation in ("create", "inspect", "terminate")
    stopped = operation == "terminate"
    send("state", sandbox_id=sandbox, state="terminated" if stopped else "ready",
         termination_reason="user_terminated" if stopped else None,
         process_status="none", exit_code=None)


try:
    os.chdir(ROOT / "guest")
    signal.alarm(20)
    if ENGINE == "modal":
        modal()
    else:
        sys.exit(container(sys.argv[1:]))
except BrokenPipeError:
    # A rejected transfer may cancel our output before the writer returns.
    sys.exit(1)
except Exception:
    (ROOT / "fixture-error").write_text(traceback.format_exc())
    sys.exit(1)
