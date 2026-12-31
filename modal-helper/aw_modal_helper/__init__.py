"""Private process entry point. The controller alone owns durable state."""
import asyncio
from contextlib import suppress
import logging
import os
import sys

from .protocol import Channel, Failure, OPERATIONS, descriptors
from .provider import Request
from .setup import SDK_VERSION, load_sdk


def category(exc, sdk):
    if isinstance(exc, Failure):
        return exc.args[0]
    if isinstance(exc, TimeoutError):
        return "timeout"
    if sdk is not None:
        errors = sdk.exception
        if isinstance(exc, (errors.AuthError, errors.PermissionDeniedError)):
            return "auth"
        if isinstance(exc, errors.NotFoundError):
            return "not_found"
        if isinstance(exc, (errors.AlreadyExistsError, errors.ConflictError)):
            return "conflict"
        if isinstance(exc, errors.TimeoutError):
            return "timeout"
        if isinstance(exc, errors.InvalidError):
            return "invalid"
        if isinstance(exc, (OSError, errors.ConnectionError, errors.ServiceError, errors.ResourceExhaustedError)):
            return "unavailable"
    return "unknown"


async def serve(control, pipes):
    channel = Channel(control)
    sdk = request = None
    stage = "hello"
    try:
        try:
            await channel.receive({"hello"})
            sdk = load_sdk()
            await channel.send("hello", helper="3", sdk=SDK_VERSION)
            stage = "preflight"
            kind, body = await channel.receive(OPERATIONS)
            request = Request(sdk, channel)
            result = await request.run(kind, body, pipes)
            request.stage = "complete"
        finally:
            # EOF is part of the contract. A successful response is not
            # sufficient without complete delivery of both byte streams.
            for fd in pipes:
                os.close(fd)
            if request is not None:
                await request.close()
        await channel.send("complete" if kind == "exec" else "state", **result)
        return 0
    except Exception as exc:
        if channel.operation_id is not None:
            with suppress(OSError):
                await channel.send(
                    "failure", category=category(exc, sdk),
                    stage=request.stage if request is not None else stage,
                )
        return 1


def main():
    # Even an SDK exception during startup or interpreter shutdown must
    # never reach the caller's archive, diagnostics or logs.
    try:
        with open(os.devnull, "w") as sink:
            os.dup2(sink.fileno(), 1)
            os.dup2(sink.fileno(), 2)
        logging.disable()
        if len(sys.argv) != 1 or not sys.flags.isolated or not sys.flags.no_site:
            return 1
        control, pipes = descriptors()
        with control:
            return asyncio.run(serve(control, pipes))
    except Exception:
        return 1
