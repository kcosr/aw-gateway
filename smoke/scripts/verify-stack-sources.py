#!/usr/bin/env python3
"""Verify both applications against one Runtime before using supplied binaries."""

import argparse
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "release-tools"))

from verify import VerificationError, git_identity, toml, verify_schema, verify_sources


def checkout(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or path.is_symlink() or not path.is_dir():
        raise SystemExit(f"expected an absolute checkout directory, got {value!r}")
    return path.resolve(strict=True)


def proxy_protocols_commit(root: Path, expected: str, runtime: dict) -> str:
    # Establish the requested commit and every worktree byte before running
    # that checkout's verifier. Gateway's graph covers only its own inputs.
    identity = git_identity(root)
    if identity["commit"] != expected:
        raise VerificationError(f"unexpected Proxy revision at {root}")
    pins = {"access-runtime": runtime,
            "agent-protocols": git_identity(root.parent / "agent-protocols")}
    doc = toml(root / "DEPENDENCIES.toml")
    if type(doc.get("schema_version")) is not int or doc != {"schema_version": 1, "dependencies": pins}:
        raise VerificationError("Proxy pins do not match the selected library commits and trees")
    tool = root / "scripts/release-tools/verify.py"
    if tool.resolve(strict=True) != tool:
        raise VerificationError("expected a regular Proxy verifier")
    command = [sys.executable, "-I", "-B", str(tool), "--product", "acl-proxy", "--schema-only"]
    if json.loads(subprocess.check_output(command, cwd=root)) != pins:
        raise VerificationError("Proxy schema disagrees with verified sources")
    return pins["agent-protocols"]["commit"]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    for role in ("gateway", "proxy", "runtime"):
        parser.add_argument(f"--{role}", nargs=2, metavar=("PATH", "COMMIT"), required=True)
    args = parser.parse_args()
    gateway, proxy, runtime = (
        checkout(pair[0]) for pair in (args.gateway, args.proxy, args.runtime)
    )
    if gateway != ROOT:
        raise SystemExit("aw-repo must be the repository containing this harness")
    for consumer in (gateway, proxy):
        if consumer.parent / "access-runtime" != runtime:
            raise SystemExit(f"{consumer} must use the selected access-runtime sibling")

    # Artifact smoke hosts do not need Cargo. The source gate covers exact pins,
    # commits, trees and clean inputs. Build qualification verifies the Cargo graph.
    aw = verify_sources(gateway, "aw-gateway")
    verify_schema(gateway, "aw-gateway")
    for name, expected in (("aw-gateway", args.gateway[1]), ("access-runtime", args.runtime[1])):
        actual = aw[name]["commit"]
        if actual != expected:
            raise SystemExit(f"{name} HEAD is {actual}, expected {expected}")
    print(proxy_protocols_commit(proxy, args.proxy[1], aw["access-runtime"]))


if __name__ == "__main__":
    try:
        main()
    except (VerificationError, OSError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"source verification failed: {error}") from None
