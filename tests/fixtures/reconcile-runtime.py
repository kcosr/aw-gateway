#!/usr/bin/env python3
"""Single-instance CLI runtime. Persist the labels actually supplied by Gateway."""
import json
import os
from pathlib import Path
import sys
import time


def hold_launcher():
    # The test kills just the launcher. Never leave a long-lived exec behind.
    parent = os.getppid()
    ready = Path(f"ready-{parent}")
    ready.touch()
    try:
        deadline = time.monotonic() + 20
        while os.getppid() == parent and time.monotonic() < deadline:
            if Path("release").exists():
                break
            time.sleep(0.01)
    finally:
        ready.unlink(missing_ok=True)


# The test owns this independent guest process. A one-byte tick requests a
# write and the reply acknowledges it, so no assertion depends on elapsed time.
if sys.argv[1:] == ["writer"]:
    state = Path("container")
    guest = json.loads(state.read_text())
    workspace = Path(guest["Config"]["Labels"]["io.aw-gateway.workspace.source"])
    while tick := sys.stdin.buffer.read(1):
        current = json.loads(state.read_text()) if state.exists() else None
        if not current or current["Id"] != guest["Id"] or not current["State"]["Running"]:
            print("-", end="", flush=True)
            break
        with (workspace / "retained").open("ab") as output:
            output.write(tick)
        print("+", end="", flush=True)
    sys.exit(0)


os.chdir(os.environ["AW_GATEWAY_FIXTURE_ROOT"])
kind = os.environ["AW_GATEWAY_FIXTURE_RUNTIME"]
if kind == "docker":
    assert os.environ["DOCKER_HOST"] == "unix:///unused/test.sock"
elif kind == "colima":
    assert os.environ["DOCKER_HOST"].endswith("/.colima/reconcile/docker.sock")

args = sys.argv[1:]
if args[0] == "container":
    args.pop(0)
action = args[0]
file = Path("container")
container = json.loads(file.read_text()) if file.exists() else None

resources = os.environ.get("AW_GATEWAY_FIXTURE_RESOURCES")
if resources:
    sys.dont_write_bytecode = True
    import container_resources
    container_resources.observe(kind, args, container, file)

if args == ["system", "connection", "list", "--format", "json"]:
    print("[]")
elif action == "inspect":
    if container is None or args[-1] not in (container["Name"], container["Id"]):
        print("[]")
        if kind == "podman":
            print(f"Error: no such container {args[-1]}", file=sys.stderr)
            sys.exit(125)
        print(f"Error: No such container: {args[-1]}", file=sys.stderr)
        sys.exit(1)
    print(json.dumps([container]))
elif action == "exists":
    sys.exit(0 if container is not None else 1)
elif action == "run":
    assert container is None
    if Path("reject-run").exists():
        print("image not found", file=sys.stderr)
        sys.exit(125)
    labels = dict(args[i + 1].split("=", 1) for i, arg in enumerate(args) if arg == "--label")
    container = {
        "Id": "a" * 64,
        "Name": args[args.index("--name") + 1],
        "State": {"Status": "running", "Running": True, "Pid": 1234},
        "Config": {"Labels": labels},
    }
    if resources:
        container_resources.after_start(kind, args, container)
    if Path("signal-run").exists():
        import signal
        if Path("signal-run").read_text() == "created":
            file.write_text(json.dumps(container))
        else:
            Path("late").write_text(json.dumps(container))
        os.kill(os.getpid(), signal.SIGTERM)
    elif Path("delay").exists():
        Path("late").write_text(json.dumps(container))
        hold_launcher()
    else:
        if "--rm" in args:
            Path("auto-remove").touch()
        file.write_text(json.dumps(container))
elif action == "exec":
    if "hold-session" in args:
        hold_launcher()
    elif args[-1] == "editor":
        assert container["Id"] in args
        probe = Path("probe").read_text()
        if probe.isdecimal():
            sys.exit(int(probe))
        print(probe)
elif action == "unshare" and args[1:4] == ["rm", "-rf", "--"]:
    import shutil
    workspace = Path.cwd() / "aw-gateway/worker-job-first"
    assert Path(args[4]).resolve() == workspace
    shutil.rmtree(workspace)
elif action == "start":
    with Path("actions").open("a") as log:
        print(*args, file=log)
    assert container is not None and args[-1] == container["Id"]
    container["State"] = {"Status": "running", "Running": True, "Pid": 1234}
    if resources:
        container_resources.after_start(kind, args, container)
    file.write_text(json.dumps(container))
elif action in ("stop", "rm"):
    with Path("actions").open("a") as log:
        print(*args, file=log)
    assert args[-1] == container["Id"]
    if action == "stop":
        assert container["State"]["Running"]
        if Path("auto-remove").exists():
            file.unlink()
            sys.exit(0)
        container["State"] = {"Status": "exited", "Running": False, "Pid": 0}
        file.write_text(json.dumps(container))
    else:
        assert container["State"]["Status"] in ("created", "exited")
        if Path("fail-rm").exists():
            sys.exit(125)
        file.unlink()
else:
    sys.exit(f"unexpected runtime command {args}")
