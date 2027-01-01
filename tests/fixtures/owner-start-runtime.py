#!/usr/bin/env python3
"""Simulate Podman startup around Gateway's durable owner record."""
import json
import os
from pathlib import Path
import runpy
import sys


os.chdir(os.environ["AW_GATEWAY_FIXTURE_ROOT"])
case = Path("case").read_text()
args = sys.argv[1:]
container = Path("container")
key = "io.aw-gateway.creation_id"
identifier = "a" * 64
if args[0] == "create":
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
    print(identifier[:12] if case == "short-id" else identifier)
elif args[0] == "start":
    # Stay stopped to exercise rollback without an agent in the fixture.
    Path("start").write_text(json.dumps(args))
    record = json.loads(Path(Path("record").read_text()).read_text())
    guest = json.loads(container.read_text())
    assert args == ["start", identifier] and record["runtime_id"] == identifier
    assert record["creation"] == guest["Config"]["Labels"][key]
elif args[0] == "rm" and case == "lost-rm":
    assert args == ["rm", identifier]
    container.unlink()
    sys.exit(137)
else:
    runpy.run_path(str(Path(__file__).with_name("reconcile-runtime.py")))
