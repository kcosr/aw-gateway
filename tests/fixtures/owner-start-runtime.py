#!/usr/bin/env python3
"""Simulate Podman startup around Gateway's durable owner record."""
import json
import os
from pathlib import Path
import runpy
import sys
import time


def pause_during(step):
    if case != "kill-" + step:
        return
    parent = os.getppid()
    Path("paused").touch()
    until = time.monotonic() + 10
    while os.getppid() == parent and time.monotonic() < until:
        time.sleep(0.01)
    sys.exit(0)


os.chdir(os.environ["AW_GATEWAY_FIXTURE_ROOT"])
case = Path("case").read_text()
args = sys.argv[1:]
container = Path("container")
key = "io.aw-gateway.creation_id"
identifier = "a" * 64
if args[0] == "ps":
    assert args == ["ps", "--all", "--filter", "label=io.aw-gateway.gateway=true", "--format", "json"]
    if case == "list-unavailable":
        sys.exit(125)
    peers = []
    if case in ("mounted", "stopping"):
        peers = [{"Names": ["ordinary"], "Image": "test", "State": ("running" if case == "mounted" else "stopping"), "Labels": {
            "io.aw-gateway.gateway": "true", "io.aw-gateway.user": "worker",
            "io.aw-gateway.uid": "1000", "io.aw-gateway.context.job": "other",
            "io.aw-gateway.workspace.source": str(Path.cwd() / "alias" / "sandbox-abc123"),
        }}]
    print(json.dumps(peers))
elif args[0] == "create":
    assert "-d" not in args and "--init=false" in args and not container.exists()
    labels = dict(args[i + 1].split("=", 1) for i, flag in enumerate(args) if flag == "--label")
    (record,) = Path("state/aw-gateway/reconcile").glob("*/*.json")
    pending = json.loads(record.read_text())
    assert pending["creation"] == labels[key] and pending["runtime_id"] is None
    Path("record").write_text(str(record))
    guest = {
        "Id": identifier,
        "Name": args[args.index("--name") + 1],
        "State": {"Status": "created", "Running": False},
        "Config": {"Labels": labels},
    }
    if case == "late":
        Path("late").write_text(json.dumps(guest))
        sys.exit(137)
    if case == "wrong-label":
        labels[key] = "b" * 64
    if case == "wrong-id":
        guest["Id"] = "b" * 64
    if case == "bad-record":
        record.chmod(0o644)
    if case != "absent":
        container.write_text(json.dumps(guest))
    pause_during("create")
    print(identifier[:12] if case == "short-id" else identifier)
elif args[0] == "start":
    # Stay stopped to exercise rollback without an agent in the fixture.
    Path("start").write_text(json.dumps(args))
    record = json.loads(Path(Path("record").read_text()).read_text())
    guest = json.loads(container.read_text())
    assert args == ["start", identifier] and record["runtime_id"] == identifier
    assert record["creation"] == guest["Config"]["Labels"][key]
    pause_during("start")
elif args[0] == "rm" and case == "lost-rm":
    assert args == ["rm", identifier]
    container.unlink()
    sys.exit(137)
else:
    runpy.run_path(str(Path(__file__).with_name("reconcile-runtime.py")))
