#!/usr/bin/env python3
"""Offline model of the Modal helper. Each invocation handles one real gateway request.

The fake records synthetic requests outside the gateway state tree. It never
imports a provider SDK or opens a network connection. The only guest programs it
runs are the gateway's own copier, kept below a directory for that sandbox, and
its guard for an owner's worker.
"""

from contextlib import suppress
import fcntl
import json
import os
from pathlib import Path
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import threading
import traceback


def log(event, **fields):
    with Path("events").open("a") as file:
        file.write(json.dumps(dict(event=event, **fields)) + "\n")


def receive(kind=None):
    header = reader.read(4)
    if not header:
        # A stop or a lost controller can withhold the durable acknowledgement.
        raise ConnectionAbortedError
    size, = struct.unpack(">I", header)
    assert 0 < size <= 262144
    frame = json.loads(reader.read(size))
    assert set(frame) == {"version", "operation_id", "generation", "type", "body"}
    assert type(frame["version"]) is int and frame["version"] == 1
    if kind is not None:
        assert frame["type"] == kind
    return frame


def send(kind, **body):
    frame = dict(envelope, type=kind, body=body)
    if kind == "hello" and fault == "wrong-operation":
        frame["operation_id"] = "a" * 32 if frame["operation_id"] != "a" * 32 else "b" * 32
    encoded = json.dumps(frame).encode()
    # Exercise stream framing without assuming a single read per message.
    header = struct.pack(">I", len(encoded))
    control.sendall(header[:2])
    control.sendall(header[2:] + encoded)


def expect(kind):
    frame = receive(kind)
    assert all(frame[key] == value for key, value in envelope.items())
    return frame["body"]


def pause(point):
    if fault != point:
        return
    Path(point).touch()
    while not Path("release").exists():
        if select.select([control], [], [], 0.01)[0]:
            # The test may kill the controller with this operation in flight.
            sys.exit(0)


def copier(argv, root):
    """Stream through the real guest copier, which may stop before its input ends."""
    # Move the workspace path below this sandbox. Everything else is unchanged.
    argv[7] = str(root) + argv[7]
    child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, bufsize=0)
    received, drained, sent = 0, False, 0

    def forward():
        nonlocal received, drained
        with child.stdin, suppress(BrokenPipeError):
            while child.poll() is None and not drained:
                if select.select([source], [], [], 0.01)[0]:
                    data = os.read(source.fileno(), 65536)
                    received += len(data)
                    drained = not data
                    child.stdin.write(data)

    feeder = threading.Thread(target=forward, daemon=True)
    feeder.start()
    while data := child.stdout.read(65536):
        output.write(data)
        output.flush()
        sent += len(data)
    diagnostic = child.stderr.read()
    code = child.wait()
    feeder.join()
    log("copied", received=received, drained=drained, sent=sent)
    return code, received, drained, sent, diagnostic


def guard(argv, work, instance):
    """Relay the real worker guard until it exits, or None once the sandbox ends."""
    child = subprocess.Popen(argv, cwd=work, env={"PATH": os.environ["PATH"]}, bufsize=0,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    received, drained, sent, diagnostic = 0, False, 0, b""
    streams = [control, source, child.stdout, child.stderr]
    try:
        while child.stdout in streams or child.stderr in streams:
            if (instance / "terminal").exists():
                return None
            for stream in select.select(streams, [], [], 0.01)[0]:
                if stream is control:
                    raise ConnectionAbortedError
                data = os.read(stream.fileno(), 65536)
                if not data:
                    streams.remove(stream)
                if stream is child.stdout:
                    output.write(data)
                    output.flush()
                    sent += len(data)
                elif stream is child.stderr:
                    diagnostic += data
                elif data:
                    received += len(data)
                    try:
                        child.stdin.write(data)
                    except BrokenPipeError:  # The worker failed before its input ended.
                        streams.remove(source)
                else:
                    drained = True
                    child.stdin.close()
        return child.wait(), received, drained, sent, diagnostic
    finally:
        if child.poll() is None:
            child.terminate()
            child.wait()


def check(suite, work):
    """A build: read the uploaded input, leave a report and print to both streams."""
    assert source.read() == b""
    (work / "out").mkdir(exist_ok=True)
    data = (work / "inputs/source").read_bytes()
    (work / "out/report").write_bytes(suite.encode() + b":" + data)
    return 3 if suite == "fail" else 0, f"checking {suite}\n".encode(), b"1 warning\n"


def in_use(instance):
    """Whether an earlier helper still serves a command in this sandbox."""
    with (instance / "lease").open("a") as lease:
        try:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def execute(request, instance):
    lease = (instance / "lease").open("a")
    fcntl.flock(lease, fcntl.LOCK_EX)  # Held until this helper is done.
    process = "ex-" + envelope["operation_id"]
    (instance / "process").write_text(process)
    pause("before-exec-id")
    send("exec_started", process_id=process)
    assert expect("recorded") == {}
    pause("after-exec-id")
    if fault == "stream-error":
        send("failure", category="input_incomplete", stage="stream")
        return
    argv = request["argv"]
    root = instance.resolve() / "root"
    code = received = sent = 0
    payload = diagnostic = b""
    # The copier and the worker guard are both Python, with different flags.
    program = "guard" if argv[1:4] == ["-I", "-u", "-c"] else argv[0]
    drained = program != "early-exit"
    if program == "guard" and fault == "bad-pid":
        payload, drained = b"worker\n", False
    elif program == "guard":
        result = guard(argv, root / request["cwd"].lstrip("/"), instance)
        if result is None:
            return send("failure", category="unavailable", stage="stream")
        code, received, drained, sent, diagnostic = result
    elif program == "python3":
        code, received, drained, sent, diagnostic = copier(argv, root)
    elif program == "/opt/check":
        code, payload, diagnostic = check(argv[1], root / request["cwd"].lstrip("/"))
    elif program == "exit":
        code = int(argv[1])
    elif program == "duplex":
        # Send more than a pipe buffer before consuming input to require independent pumps.
        diagnostic = b"\xff\x00\x80" * 100000
    error.write(diagnostic)
    error.close()
    if program not in ("guard", "python3", "/opt/check", "early-exit"):
        payload = source.read()
        received = len(payload)
    source.close()
    if fault == "break-output":
        payload = b"x" * (256 * 1024)
    output.write(payload)
    output.close()
    reply = dict(exit_code=code, stdin_bytes=received, stdout_bytes=sent + len(payload),
                 stderr_bytes=len(diagnostic), stdin_eof=drained, stdout_eof=True, stderr_eof=True)
    if fault == "wrong-count":
        reply["stdout_bytes"] += 1
    if fault == "missing-eof":
        reply["stderr_eof"] = False
    if fault == "lost-input":
        reply["stdin_eof"] = False
    if fault == "bad-exit":
        reply["exit_code"] = -1
    if fault == "no-complete":
        return
    send("complete", **reply)
    if fault == "duplicate":
        send("complete", **reply)
    if fault == "unclean-exit":
        sys.exit(1)


def serve():
    hello = receive("hello")
    for key in ("version", "operation_id", "generation"):
        envelope[key] = hello[key]
    for key in ("operation_id", "generation"):
        assert re.fullmatch("[0-9a-f]{32}", envelope[key])
    assert hello["body"] == {}
    if fault == "oversize":
        control.sendall(struct.pack(">I", 262145))
        return
    send("hello", helper="2" if fault == "old-helper" else "3",
         sdk="0.1" if fault == "old-sdk" else "1.7.1")
    if fault in ("wrong-operation", "old-sdk", "old-helper"):
        return

    request = receive()
    assert all(request[key] == value for key, value in envelope.items())
    op, body = request["type"], request["body"]
    generation = envelope["generation"]
    sandbox = "sb-" + generation
    instance = Path(sandbox)
    if Path("unavailable").exists() and op not in ("create", "exec"):
        return send("failure", category="unavailable", stage=op)
    log(op, generation=generation, body=body)
    if op in ("create", "recover"):
        assert body["app"] == "builds" and body["app_id"] == "ap-Example"
    else:
        assert body["sandbox_id"] == sandbox
    if op == "create":
        assert set(body) == {"app", "app_id", "image", "resources", "workdir", "timeout", "idle_timeout", "block_network"}
        assert type(body["block_network"]) is bool
        plan = body["resources"]
        assert set(plan) == {"cpu_milli", "cpu_limit_milli", "memory_mib", "memory_limit_mib"}
        for name, limit, low, high in (
            ("cpu_milli", "cpu_limit_milli", 125, 64000),
            ("memory_mib", "memory_limit_mib", 128, 344064),
        ):
            assert type(plan[name]) is int and low <= plan[name] <= high
            assert plan[limit] is None or (type(plan[limit]) is int and plan[name] <= plan[limit] <= high)
    else:
        assert "resources" not in body and "block_network" not in body
    if fault == "ownership":
        return send("failure", category="ownership", stage="preflight")
    if op in ("create", "exec"):
        pause("before-prepare")
        send("prepared")
        timeout = expect("authorize")["timeout"]
        log("issued-" + op, generation=generation, timeout=timeout)
        rejection = f"reject-{op}-"
        if fault.startswith(rejection):
            return send("failure", stage=op, category=fault.removeprefix(rejection))
        if op == "exec":
            assert instance.is_dir() and not (instance / "terminal").exists()
            return execute(body, instance)
        assert timeout == body["timeout"]
        instance.mkdir()  # Duplicate provisioning of one generation fails the test.
        (instance / "root" / body["workdir"].lstrip("/")).mkdir(parents=True)
        pause("before-create-id")
        send("created", sandbox_id=sandbox)
        assert expect("recorded") == {}
        pause("after-create-id")
        if fault == "ready-error":
            return send("failure", category="timeout", stage="ready")
    elif op == "terminate":
        if fault == "stop-error":
            return send("failure", category="unavailable", stage="terminate")
        assert instance.is_dir()
        if in_use(instance):
            log("terminate-in-use")
        if fault != "still-stopping":
            (instance / "terminal").write_text("user_terminated")
    else:
        assert op in ("ready", "inspect", "recover")
    if not instance.exists() or (op == "recover" and fault == "invisible"):
        return send("failure", category="not_found", stage=op)

    reason = instance / "terminal"
    process_status, code = "none", None
    if body.get("process_id"):
        assert (instance / "process").read_text() == body["process_id"]
        if fault == "running" or fault == "missing":
            process_status = fault
        else:
            process_status, code = "exited", 7
    state = "terminating" if fault == "still-stopping" else "ready"
    result = dict(
        sandbox_id="sb-Wrong" if fault == "wrong-id" else sandbox,
        state="terminated" if reason.exists() else state,
        termination_reason=reason.read_text() if reason.exists() else None,
        process_status=process_status,
        exit_code=code,
    )
    pause("before-state")
    send("state", **result)


os.chdir(Path(__file__).resolve().parent)
Path("invoked").touch()
signal.alarm(20)
try:
    assert len(sys.argv) == 1 and "host-canary" not in os.environ.values()
    assert os.environ["HOME"] == "/"
    assert os.environ["PATH"] == "/usr/bin:/bin"
    assert os.environ["MODAL_PROFILE"] == "builder"
    assert os.environ["MODAL_ENVIRONMENT"] == "development"
    assert os.environ["MODAL_SANDBOX_V2"] == "1"
    assert Path(os.environ["MODAL_CONFIG_PATH"]) == Path.cwd() / "profile.toml"
    if Path("ca.pem").exists():
        assert os.environ["HTTPS_PROXY"] == "http://proxy.example.test:8443"
        assert "MODAL_DISABLE_API_PROXY" not in os.environ
        assert Path(os.environ["MODAL_EXTRA_CA_CERT_FILE"]) == Path.cwd() / "ca.pem"
    else:
        assert os.environ["MODAL_DISABLE_API_PROXY"] == "1"
        assert "HTTPS_PROXY" not in os.environ and "MODAL_EXTRA_CA_CERT_FILE" not in os.environ
    if sys.platform == "linux":
        expected = {int(os.environ[f"AW_MODAL_{name}_FD"])
                    for name in ("CONTROL", "STDIN", "STDOUT", "STDERR")}
        assert len(expected) == 4
        # Exclude the transient listdir descriptor, now closed.
        active = {int(fd) for fd in os.listdir("/proc/self/fd")
                  if os.path.exists(f"/proc/self/fd/{fd}")}
        assert active == {0, 1, 2} | expected, active
    control = socket.socket(fileno=int(os.environ["AW_MODAL_CONTROL_FD"]))
    reader = control.makefile("rb")
    source = os.fdopen(int(os.environ["AW_MODAL_STDIN_FD"]), "rb")
    output = os.fdopen(int(os.environ["AW_MODAL_STDOUT_FD"]), "wb")
    error = os.fdopen(int(os.environ["AW_MODAL_STDERR_FD"]), "wb")
    # SDK output and ambient logs must never contaminate the forwarded pipes.
    print("helper-canary", flush=True)
    print("helper-canary", file=sys.stderr, flush=True)
    envelope = {}
    fault = Path("fault").read_text() if Path("fault").exists() else ""
    serve()
except ConnectionError:
    # Closing the control channel after a malformed frame cancels the helper.
    sys.exit(1)
except Exception:
    Path("fixture-error").write_text(traceback.format_exc())
    raise
