#!/usr/bin/env python3
"""Simulate a native Docker engine around Gateway's durable owner record.

Each engine identity has its own inventory. A violation of the expected
command contract is appended to `unexpected`, so a test that expects the
Gateway command to fail cannot pass because of a fixture error.
"""
import json
import os
from pathlib import Path
import sys
import time

ENDPOINT = "unix:///var/run/docker.sock"
GATEWAY = "io.aw-gateway.gateway"
CREATION = "io.aw-gateway.creation_id"
SOURCE = "io.aw-gateway.workspace.source"
OWN = "a" * 64
PEER = "b" * 64


def violation(message):
    with Path("unexpected").open("a") as log:
        print(f"{message}: {sys.argv[1:]}", file=log)
    sys.exit(2)


def require(condition, message):
    if not condition:
        violation(message)


def log(name, words):
    with Path(name).open("a") as output:
        print(*words, file=output)


def state(status):
    return {
        "Status": status,
        "Running": status in ("running", "paused", "restarting"),
        "Paused": status == "paused",
        "Restarting": status == "restarting",
        "Dead": status == "dead",
        "Pid": 4321 if status in ("running", "paused") else 0,
    }


def bind(source):
    return {
        "Type": "bind",
        "Source": str(source),
        "Destination": "/work",
        "Mode": "",
        "RW": True,
        "Propagation": "rprivate",
    }


def host_config():
    return {
        "Init": False,
        "PidMode": "",
        "UsernsMode": "",
        "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0},
    }


def peer(case):
    """Another Gateway guest in the same engine, or None."""
    workspace = Path.cwd() / "aw-gateway" / "sandbox-abc123"
    alias = Path.cwd() / "alias" / "sandbox-abc123"
    other = Path.cwd() / "aw-gateway" / "other"
    # status, workspace label, bind mount source
    known = {
        "peer-label": ("running", alias, None),
        "peer-bind": ("running", None, workspace),
        "peer-parent": ("running", None, workspace.parent),
        "peer-child": ("running", None, workspace / "subdir"),
        "peer-paused": ("paused", None, alias),
        "peer-restarting": ("restarting", None, workspace),
        "peer-exited": ("exited", workspace, workspace),
        "peer-elsewhere": ("running", other, other),
        # Docker reports null instead of an empty list.
        "null-lists": ("running", None, None),
    }
    if case not in known:
        return None
    status, label, source = known[case]
    labels = {
        GATEWAY: "true",
        "io.aw-gateway.user": "worker",
        "io.aw-gateway.uid": "1000",
        "io.aw-gateway.context.job": "other",
    }
    if label is not None:
        labels[SOURCE] = str(label)
    settings = host_config()
    settings["Init"] = True
    return {
        "Id": PEER,
        "Name": "/ordinary",
        "State": state(status),
        "Config": {"User": "worker", "Labels": labels},
        "HostConfig": settings,
        "Mounts": [bind(source)] if source is not None else None if case == "null-lists" else [],
    }


def main():
    case = Path("case").read_text().strip()
    args = sys.argv[1:]
    # A context or another host selected by the calling shell must not
    # redirect any command away from the configured local socket.
    require(os.environ.get("DOCKER_HOST") == ENDPOINT, "command left the pinned Docker socket")
    require("DOCKER_CONTEXT" not in os.environ, "command kept an inherited Docker context")

    selected = Path("engine")
    engine = selected.read_text().strip() if selected.exists() else "engine-a"
    primary = engine == "engine-a"
    store = Path("container" if primary else f"container-{engine}")
    own = json.loads(store.read_text()) if store.exists() else None
    other = peer(case) if primary else None
    guests = [guest for guest in (own, other) if guest is not None]

    if args and args[0] == "container":
        args = args[1:]
    require(args, "missing runtime command")
    action = args[0]

    if action == "info":
        require(args == ["info", "--format", "{{json .}}"], "unexpected engine query")
        if case == "info-unavailable":
            print("Cannot connect to the Docker daemon at " + ENDPOINT, file=sys.stderr)
            sys.exit(1)
        security = {
            "rootless": ["name=seccomp,profile=builtin", "name=rootless", "name=cgroupns"],
            "userns": ["name=apparmor", "name=seccomp,profile=builtin", "name=userns"],
        }.get(case, ["name=seccomp"])
        print(json.dumps({
            "ID": engine,
            "OSType": "windows" if case == "windows" else "linux",
            "SecurityOptions": None if case == "null-lists" else security,
        }))
    elif action == "ps":
        require(
            args == ["ps", "--all", "--quiet", "--no-trunc", "--filter", f"label={GATEWAY}=true"],
            "unexpected listing",
        )
        if case == "list-unavailable":
            print("Error response from daemon: listing failed", file=sys.stderr)
            sys.exit(1)
        for guest in guests:
            if guest["Config"]["Labels"].get(GATEWAY) == "true":
                print(guest["Id"])
        if primary and case in ("peer-vanished", "peer-unreadable"):
            # Listed here, then removed or unreachable before its inspection.
            print(PEER)
    elif action == "inspect":
        require(len(args) == 2, "unexpected inspection")
        if primary and case == "peer-unreadable" and args[1] == PEER:
            print("Error response from daemon: request timed out", file=sys.stderr)
            sys.exit(1)
        for guest in guests:
            if args[1] in (guest["Id"], guest["Name"].lstrip("/")):
                print(json.dumps([guest]))
                return
        print("[]")
        print(f"Error response from daemon: No such container: {args[1]}", file=sys.stderr)
        sys.exit(1)
    elif action == "create":
        log("creates", args)
        require(own is None, "created a second guest")
        require("-d" not in args and "--detach" not in args, "create must not start the guest")
        require("--init=false" in args and "--init" not in args, "agent must be PID 1")
        require("--user" in args and args[args.index("--user") + 1] == "0:0", "agent must run as root")
        for option in ("--userns", "--passwd-entry", "--restart", "--rm", "--pid"):
            require(not any(arg.split("=")[0] == option for arg in args), f"unexpected {option}")
        labels = dict(args[i + 1].split("=", 1) for i, flag in enumerate(args) if flag == "--label")
        require(labels.get(GATEWAY) == "true" and CREATION in labels, "missing creation labels")
        records = [
            path for path in Path("state/aw-gateway/reconcile").glob("*/*.json")
            if json.loads(path.read_text())["creation"] == labels[CREATION]
        ]
        require(len(records) == 1, "creation was not recorded before create")
        (record,) = records
        require(json.loads(record.read_text())["runtime_id"] is None, "guest pinned before create")
        Path("record").write_text(str(record))
        guest = {
            "Id": OWN,
            "Name": "/" + args[args.index("--name") + 1],
            "State": state("created"),
            "Config": {"User": "0:0", "Labels": labels},
            "HostConfig": host_config(),
            "Mounts": [bind(labels[SOURCE])],
        }
        if case == "init":
            guest["HostConfig"]["Init"] = True
        elif case == "init-unset":
            guest["HostConfig"]["Init"] = None
        elif case == "host-pid":
            guest["HostConfig"]["PidMode"] = "host"
        elif case == "userns-host":
            guest["HostConfig"]["UsernsMode"] = "host"
        elif case == "restart":
            guest["HostConfig"]["RestartPolicy"]["Name"] = "always"
        elif case == "nonroot":
            guest["Config"]["User"] = "worker"
        if case in ("late-error", "late-killed"):
            # The client lost the daemon's answer. The guest appears later.
            Path("late").write_text(json.dumps(guest))
            print("Error response from daemon: context canceled", file=sys.stderr)
            sys.exit(1 if case == "late-error" else 137)
        store.write_text(json.dumps(guest))
        if case == "swap-after-create":
            # A different daemon now answers on the same socket.
            selected.write_text("engine-b")
        print(OWN)
    elif action == "start":
        # Stay stopped to exercise rollback without an agent in the fixture.
        Path("start").write_text(json.dumps(args))
        require(own is not None and args == ["start", own["Id"]], "start must name the full saved ID")
        record = json.loads(Path(Path("record").read_text()).read_text())
        require(record["runtime_id"] == own["Id"], "guest started before its ID was saved")
        require(record["creation"] == own["Config"]["Labels"][CREATION], "started another creation")
        if case == "kill-start":
            # The engine runs the guest. The test then kills its owner.
            own["State"] = state("running")
            store.write_text(json.dumps(own))
            parent = os.getppid()
            Path("paused").touch()
            until = time.monotonic() + 10
            while os.getppid() == parent and time.monotonic() < until:
                time.sleep(0.01)
    elif action == "stop":
        log("actions", args)
        require(own is not None and args[-1] == own["Id"], "stop must name the full saved ID")
        if own["State"]["Running"]:
            own["State"] = state("exited")
            store.write_text(json.dumps(own))
        if case == "swap-after-stop":
            # The stop has answered. A different daemon takes over the socket.
            selected.write_text("engine-b")
    elif action == "rm":
        log("actions", args)
        require(own is not None and args == ["rm", own["Id"]], "removal must name the full saved ID")
        require(own["State"]["Status"] in ("created", "exited"), "removed a live guest")
        store.unlink()
    else:
        violation("unexpected runtime command")


os.chdir(os.environ["AW_GATEWAY_FIXTURE_ROOT"])
try:
    main()
except Exception as error:  # Report fixture faults instead of imitating an engine failure.
    violation(f"fixture error {error!r}")
