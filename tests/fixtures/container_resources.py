"""Resource-aware behavior for the single-instance CLI fixture.

Build native inspection fields from run flags, independently of Gateway's
label. Only the embedded copy codec runs as a guest program.
"""
from decimal import Decimal
import json
import os
from pathlib import Path
import sys


FAULT = Path("fault").read_text() if Path("fault").exists() else ""
RECORD = "io.aw-gateway.resources"
CORE_SERVICES = "io.aw-gateway.core-services.v1"


def capabilities(kind, args):
    memory = FAULT != "no-memory"
    cpu = FAULT != "no-cpu"
    if kind == "podman":
        assert args == ["info", "--format", "json"]
        controllers = [name for name, present in (("cpu", cpu), ("memory", memory)) if present]
        return {"host": {
            "cgroupVersion": "v1" if FAULT == "unsupported" else "v2",
            "security": {"rootless": True},
            "cgroupManager": "cgroupfs",
            "cgroupControllers": controllers,
        }}
    assert args == ["info", "--format", "{{json .}}"]
    return {"CgroupDriver": "systemd", "MemoryLimit": memory,
            "CpuCfsQuota": cpu, "CpuCfsPeriod": FAULT != "unsupported"}


def after_start(kind, args, container):
    if args[0] == "run":
        def option(name):
            return args[args.index(name) + 1] if name in args else "0"

        container["HostConfig"] = {
            "NetworkMode": option("--network") if "--network" in args else "bridge",
            "CpuPeriod": int(option("--cpu-period")),
            "CpuQuota": int(option("--cpu-quota")),
            "NanoCpus": int(Decimal(option("--cpus")) * 1_000_000_000),
            "Memory": int(option("--memory").removesuffix("m")) * 1_048_576,
        }

    if kind == "podman":
        container["HostConfig"]["CgroupManager"] = "cgroupfs"
        container["State"]["CgroupPath"] = "/runner" if FAULT == "inherited-cgroup" else "/" + container["Id"]

    labels = container["Config"]["Labels"]
    if FAULT == "ignored-network":
        container["HostConfig"]["NetworkMode"] = "bridge"
    elif FAULT == "unexpected-core-services":
        labels[CORE_SERVICES] = "private-canary"
    elif FAULT == "missing-evidence":
        del container["HostConfig"]
    elif FAULT == "ignored-memory":
        container["HostConfig"]["Memory"] = 0
    elif FAULT == "missing-record":
        del labels[RECORD]
    elif FAULT == "substitution":
        # A coherent pair that differs from the requested plan.
        labels[RECORD] = "1:2000:512:cores:-"
        container["HostConfig"]["NanoCpus"] = 2_000_000_000


def between_inspects(container, file):
    # The caller returns the original first snapshot. Only the next command
    # sees the concurrent engine change. No timing or timestamp assumptions.
    if FAULT == "appeared":
        assert container is None
        Path("next-instance").rename(file)
    elif FAULT == "disappeared":
        file.unlink()
    elif FAULT in ("exited", "exited-unsupported", "replaced", "changed-limit",
                   "changed-network", "changed-core-services"):
        next_instance = json.loads(file.read_text())
        if FAULT in ("exited", "exited-unsupported"):
            next_instance["State"] = {"Status": "exited", "Running": False, "Pid": 0}
        elif FAULT == "changed-network":
            next_instance["HostConfig"]["NetworkMode"] = "bridge"
        elif FAULT == "changed-core-services":
            next_instance["Config"]["Labels"][CORE_SERVICES] = "private-canary"
        elif FAULT == "replaced":
            next_instance["Id"] = "b" * 64
        else:
            next_instance["HostConfig"]["Memory"] = 0
        file.write_text(json.dumps(next_instance))
    else:
        return
    if FAULT == "exited-unsupported":
        Path("fault").write_text("unsupported")
    else:
        Path("fault").unlink()


def inventory(kind, container):
    if not container:
        return []
    labels = container["Config"]["Labels"]
    name = container["Name"]
    row = {"Names": [name], "Image": "test/worker",
           "State": container["State"]["Status"], "Labels": labels}
    if kind != "podman":
        row["Names"] = name
        row["Labels"] = ",".join(f"{k}={v}" for k, v in labels.items())
    return [row]


def observe(kind, args, container, file):
    action = args[0]
    codec = None
    # Exclude wrapper scripts and the embedded guest source from the log.
    if action == "exec" and "aw-gateway-exec" in args:
        command = args[args.index("aw-gateway-exec") + 3:]
        action = "guest"
        if command[:5] == ["python3", "-I", "-B", "-S", "-c"]:
            codec = command
        recorded = ["copy"] if codec else command
    else:
        recorded = args[1:] if action == "run" else []
    with Path("events").open("a") as events:
        print(json.dumps({"action": action, "args": recorded}), file=events)
    if action == "info":
        print(json.dumps(capabilities(kind, args)))
        sys.exit(0)
    if action == "ps":
        print(json.dumps(inventory(kind, container)))
        sys.exit(0)
    if action == "port" and Path("ssh-port").exists():
        print("127.0.0.1:" + Path("ssh-port").read_text().strip())
        sys.exit(0)
    if action == "inspect":
        between_inspects(container, file)
    if codec:
        assert container["State"]["Running"]
        assert codec[6] in ("send", "receive")
        assert Path(codec[7]).resolve().is_relative_to(Path("guest").resolve())
        os.execvp("python3", codec)
