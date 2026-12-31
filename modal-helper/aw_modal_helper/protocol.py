"""Version 1 private framing. No CLI or SDK text crosses this channel."""
import asyncio
import json
import os
import re
import socket
import stat
import struct


MAX_FRAME = 256 * 1024
OPERATIONS = {
    "create": "app app_id image resources workdir timeout idle_timeout block_network",
    "inspect": "sandbox_id process_id",
    "recover": "app app_id",
    "ready": "sandbox_id",
    "terminate": "sandbox_id",
    "exec": "sandbox_id argv env cwd",
}
SCHEMA = {"hello": "", "authorize": "timeout", "recorded": "", **OPERATIONS}


class Failure(Exception):
    """A closed, local error category. Never construct from provider data."""


def require(condition, category="protocol"):
    if not condition:
        raise Failure(category)


def matches(pattern, value):
    return isinstance(value, str) and re.fullmatch(pattern, value) is not None


def number(value, low, high):
    return type(value) is int and low <= value <= high


def path(value):
    return (
        isinstance(value, str)
        and value.encode().startswith(b"/")
        and "\0" not in value
        and (value == "/" or all(part not in {"", ".", ".."} for part in value[1:].split("/")))
    )


def sandbox_id(value):
    return matches(r"sb-[a-zA-Z0-9]{1,125}", value)


def process_id(value):
    return matches(r"ex-[a-f0-9]{32}", value)


def validate_resources(plan):
    require(isinstance(plan, dict) and plan.keys() == {
        "cpu_milli", "cpu_limit_milli", "memory_mib", "memory_limit_mib",
    })
    cpu, memory = plan["cpu_milli"], plan["memory_mib"]
    require(number(cpu, 125, 64000))
    require(number(memory, 128, 344064))
    require(plan["cpu_limit_milli"] is None or number(plan["cpu_limit_milli"], cpu, 64000))
    require(plan["memory_limit_mib"] is None or number(plan["memory_limit_mib"], memory, 344064))


def validate(kind, body):
    if kind in {"create", "recover"}:
        require(matches(r"[A-Za-z0-9_.-]{1,64}", body["app"]))
        require(matches(r"ap-[A-Za-z0-9]{1,125}", body["app_id"]))
        require(not matches(r"ap-[A-Za-z0-9]{22}", body["app"]) and body["app"] != body["app_id"])
    if "sandbox_id" in body:
        require(sandbox_id(body["sandbox_id"]))
    if kind == "create":
        require(matches(r"im-[A-Za-z0-9]{1,125}", body["image"]))
        require(type(body["block_network"]) is bool)
        validate_resources(body["resources"])
        require(number(body["timeout"], 60, 86400))
        require(number(body["idle_timeout"], 1, body["timeout"] - 1))
        require(path(body["workdir"]) and not set("{}").intersection(body["workdir"]))
    elif kind == "inspect":
        require(body["process_id"] is None or process_id(body["process_id"]))
    elif kind == "authorize":
        require(number(body["timeout"], 1, 86400))
    elif kind == "exec":
        argv = body["argv"]
        require(path(body["cwd"]) and isinstance(argv, list) and argv and argv[0])
        require(all(isinstance(arg, str) and "\0" not in arg for arg in argv))
        require(sum(len(arg.encode()) + 1 for arg in argv) <= 65536)
        require(isinstance(body["env"], dict))
        for key, value in body["env"].items():
            require(matches(r"[A-Z_][A-Z0-9_]*", key) and not key.startswith(("AW_", "MODAL_")))
            require(isinstance(value, str) and "\0" not in value)
            # json.loads accepts escaped unpaired surrogates.
            value.encode()


def _object(fields):
    result = dict(fields)
    require(len(fields) == len(result))
    return result


def _invalid(_):
    raise Failure("protocol")


def descriptors():
    fds = []
    for name in ("CONTROL", "STDIN", "STDOUT", "STDERR"):
        fd = int(os.environ.pop(f"AW_MODAL_{name}_FD"))
        require(fd > 2 and fd not in fds)
        info = os.fstat(fd)
        require(stat.S_ISSOCK(info.st_mode) if not fds else stat.S_ISFIFO(info.st_mode))
        os.set_inheritable(fd, False)
        os.set_blocking(fd, False)
        fds.append(fd)
    control = socket.socket(fileno=fds[0])
    require(control.family == socket.AF_UNIX and control.type == socket.SOCK_STREAM)
    control.setblocking(False)
    return control, fds[1:]


class Channel:
    def __init__(self, control):
        self.socket = control
        self.loop = asyncio.get_running_loop()
        self.operation_id = self.generation = None

    async def _read(self, size):
        buf = bytearray()
        while len(buf) < size:
            part = await self.loop.sock_recv(self.socket, size - len(buf))
            require(part)
            buf.extend(part)
        return buf

    async def receive(self, expected):
        size, = struct.unpack(">I", await self._read(4))
        require(0 < size <= MAX_FRAME)
        try:
            message = json.loads(
                (await self._read(size)).decode("utf-8"),
                object_pairs_hook=_object, parse_constant=_invalid,
            )
            require(isinstance(message, dict))
            require(message.keys() == {"version", "operation_id", "generation", "type", "body"})
            require(number(message["version"], 1, 1))
            require(matches("[0-9a-f]{32}", message["operation_id"]))
            require(matches("[0-9a-f]{32}", message["generation"]))
            if self.operation_id is None:
                self.operation_id = message["operation_id"]
                self.generation = message["generation"]
            require(message["operation_id"] == self.operation_id and message["generation"] == self.generation)
            kind, body = message["type"], message["body"]
            require(isinstance(kind, str) and kind in expected)
            require(isinstance(body, dict) and body.keys() == set(SCHEMA[kind].split()))
            validate(kind, body)
            return kind, body
        except (UnicodeError, ValueError, RecursionError):
            raise Failure("protocol") from None

    async def send(self, kind, **body):
        require(self.operation_id is not None)
        if kind != "failure":
            self._require_quiet()
        message = json.dumps(
            dict(version=1, operation_id=self.operation_id, generation=self.generation, type=kind, body=body),
            separators=(",", ":"), allow_nan=False,
        ).encode()
        require(len(message) <= MAX_FRAME)
        await self.loop.sock_sendall(self.socket, struct.pack(">I", len(message)) + message)

    def _require_quiet(self):
        try:
            self.socket.recv(1, socket.MSG_PEEK)
        except BlockingIOError:
            return
        raise Failure("protocol")

    async def guard(self, operation):
        """While a request runs both EOF and unsolicited frames cancel work."""
        try:
            self._require_quiet()
        except Exception:
            operation.close()
            raise
        watch = asyncio.create_task(self.loop.sock_recv(self.socket, 1))
        work = asyncio.create_task(operation)
        try:
            done, _ = await asyncio.wait((watch, work), return_when=asyncio.FIRST_COMPLETED)
            require(watch not in done)
            return work.result()
        finally:
            watch.cancel()
            work.cancel()
            await asyncio.gather(watch, work, return_exceptions=True)

    async def authorize(self):
        await self.send("prepared")
        _, body = await self.receive({"authorize"})
        return body["timeout"]

    async def record(self, kind, **ids):
        await self.send(kind, **ids)
        await self.receive({"recorded"})
