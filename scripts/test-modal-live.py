#!/usr/bin/env python3
"""Opt-in paid smoke test of one disposable Modal session.

The configured image needs python3, GNU tar and a writable workdir. Only
synthetic files are sent. The returned tar is checked without extracting it.
"""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
import tarfile
from tempfile import TemporaryFile
import time

MIB = 1024 * 1024
PREFIX = b"aw-gateway\x00\xff"
BUILD = f"""from pathlib import Path
import shutil

root = Path(__file__).parent
with (root / 'payload.bin').open('rb') as src, (root / 'artifact.bin').open('xb') as out:
    out.write({PREFIX!r})
    shutil.copyfileobj(src, out)
""".encode()


def require(condition):
    if not condition:
        raise ValueError("unexpected smoke test result")


def sources(file, session, mib):
    digest = hashlib.sha256(PREFIX)
    with TemporaryFile() as payload, tarfile.open(fileobj=file, mode="w") as archive:
        for _ in range(mib):
            chunk = os.urandom(MIB)
            payload.write(chunk)
            digest.update(chunk)
        payload.seek(0)
        for name, size, source in [
            ("build.py", len(BUILD), io.BytesIO(BUILD)),
            ("payload.bin", mib * MIB, payload),
        ]:
            info = tarfile.TarInfo(f"{session}/{name}")
            info.size = size
            archive.addfile(info, source)
    file.seek(0)
    return digest.digest()


def verify(file, name, size, expected):
    # Accept exactly one ordinary ustar member. Never follow links, process
    # extension headers, decompress data or allocate based on guest lengths.
    block = tarfile.BLOCKSIZE
    file.seek(0)
    info = tarfile.TarInfo.frombuf(file.read(block), "utf-8", "strict")
    require(info.name == name and info.type == tarfile.REGTYPE and info.size == size)
    digest = hashlib.sha256()
    while size:
        chunk = file.read(min(size, MIB))
        require(chunk)
        digest.update(chunk)
        size -= len(chunk)
    require(digest.digest() == expected)
    padding = -info.size % block
    tail = file.read(padding + 2 * block + tarfile.RECORDSIZE)
    require(2 * block <= len(tail) - padding < 2 * block + tarfile.RECORDSIZE)
    require((len(tail) - padding) % block == 0 and not any(tail))


class Probe:
    def __init__(self, args):
        self.command = [args.binary.absolute(), "--config", args.config.absolute()]
        self.session = "smoke-" + secrets.token_hex(16)
        self.selection = [args.target, "--session-id", self.session]
        self.variables = args.var
        self.stage = "target discovery"

    def call(self, *args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, code=0):
        result = subprocess.run(
            [*self.command, *args], stdin=stdin, stdout=stdout,
            stderr=subprocess.DEVNULL, timeout=600,
        )
        require(result.returncode == code)

    def query(self, *args):
        with TemporaryFile() as file:
            self.call(*args, "--json", stdout=file)
            require(file.tell() <= MIB)
            file.seek(0)
            return json.load(file)

    def confirm(self, operation="status", state="ready", code=None):
        choices = [f"--var={pair}" for pair in self.variables] if operation == "up" else []
        status = self.query(operation, *self.selection, *choices)
        require(status["kind"] == "modal" and status["target"] == self.selection[0])
        require(status["session_id"] == self.session and status["status"] == state)
        if state == "ready":
            require(not status["busy"] and status["next_action"] == "run")
            require(isinstance(status["resources"], dict))
            for pair in self.variables:
                key, value = pair.split("=", 1)
                require(status["target_vars"].get(key) == value)
        if code is not None:
            require(status["delivery"] == "complete" and status["command_exit_code"] == code)

    def run(self, stage, *argv, code=0, **streams):
        self.stage = stage
        start = time.monotonic()
        self.call("run", *self.selection, "--", *argv, code=code, **streams)
        elapsed = time.monotonic() - start
        self.confirm(code=code)
        print(f"{stage} passed in {elapsed:.2f}s", flush=True)

    def exercise(self, mib):
        self.stage = "provisioning"
        self.confirm(operation="up")
        self.confirm()
        with TemporaryFile() as upload:
            self.stage = "payload generation"
            expected = sources(upload, self.session, mib)
            self.run("upload", "tar", "--no-same-owner", "-xf", "-", stdin=upload)
        self.run("guest exit propagation", "python3", "-I", "-c", "raise SystemExit(7)", code=7)
        source = f"{self.session}/build.py"
        self.run("compile", "python3", "-I", "-m", "py_compile", source)
        self.run("build", "python3", "-I", source)
        name = f"{self.session}/artifact.bin"
        with TemporaryFile() as download:
            self.run("download", "tar", "--format=ustar", "-cf", "-", "--", name, stdout=download)
            self.stage = "artifact verification"
            verify(download, name, mib * MIB + len(PREFIX), expected)
        print("Single artifact and SHA-256 verified", flush=True)

    def cleanup(self):
        self.stage = "stop"
        try:
            self.call("stop", *self.selection)
        finally:
            self.confirm(state="terminated")
            print("Termination confirmed", flush=True)


def interrupt(signum, frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--target", required=True)
    parser.add_argument("--var", metavar="NAME=VALUE", action="append", default=[],
                        help="select a target resource on up (repeatable)")
    parser.add_argument("--payload-mib", type=int, default=8, help="1–512 MiB (default 8)")
    args = parser.parse_args()
    if not 1 <= args.payload_mib <= 512:
        parser.error("--payload-mib must be between 1 and 512")

    for pair in args.var:
        key, _, value = pair.partition("=")
        if not key or not value:
            parser.error("--var requires NAME=VALUE")
    probe = Probe(args)
    signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
    for sig in signals:
        signal.signal(sig, interrupt)
    try:
        targets = probe.query("targets")
        require(any(t["target"] == args.target and t.get("kind") == "modal" for t in targets))
        print(f"Modal session {probe.session} with {args.payload_mib} MiB", flush=True)
        try:
            probe.exercise(args.payload_mib)
        finally:
            for sig in signals:
                signal.signal(sig, signal.SIG_IGN)
            stage = probe.stage
            probe.cleanup()
            probe.stage = stage
    except (Exception, KeyboardInterrupt) as error:
        # Never print raw CLI output, provider errors or paths from the caller.
        print(f"{probe.stage} failed ({type(error).__name__})", file=sys.stderr)
        if probe.stage == "stop":
            print(f"Check cleanup for session {probe.session}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
