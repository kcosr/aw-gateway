"""Nonblocking pipes and the public asynchronous Modal byte streams."""
import asyncio
from contextlib import suppress
import os

from .protocol import Failure, number, require


BATCH = 16 * 1024 * 1024  # SDK 1.7.1 command router buffer limit.
IDLE_SECONDS = 0.010
MAX_BATCH_SECONDS = 0.250
EXIT_RACE_SECONDS = 2
DRAIN_ACK_SECONDS = 10


async def _ready(fd, *, writing=False):
    loop = asyncio.get_running_loop()
    wake = loop.create_future()

    def notify():
        if not wake.done():
            wake.set_result(None)

    if writing:
        loop.add_writer(fd, notify)
    else:
        loop.add_reader(fd, notify)
    try:
        await wake
    finally:
        if writing:
            loop.remove_writer(fd)
        else:
            loop.remove_reader(fd)


async def _batch(fd):
    # Each drain costs a remote round trip. Fill the buffer on sustained
    # input, flush on a short idle gap and cap latency for a slow trickle.
    loop = asyncio.get_running_loop()
    data = bytearray()
    deadline = flush_at = None
    while len(data) < BATCH:
        try:
            part = os.read(fd, min(BATCH - len(data), 65536))
        except BlockingIOError:
            try:
                async with asyncio.timeout_at(flush_at):
                    await _ready(fd)
            except TimeoutError:
                break
            continue
        if not part:
            return bytes(data), True
        data.extend(part)
        now = loop.time()
        if deadline is None:
            deadline = now + MAX_BATCH_SECONDS
        elif now >= deadline:
            break
        flush_at = min(deadline, now + IDLE_SECONDS)
    return bytes(data), False


class Stdin:
    """Keep a single writer from dispatch through acknowledgement and exit."""

    def __init__(self, writer, errors):
        self.writer = writer
        self.errors = errors
        self.exited = asyncio.Event()
        self.draining = False
        self.sent = 0
        self.eof = False

    async def send(self, fd):
        while not self.exited.is_set() and not self.eof:
            data, eof = await _batch(fd)
            self.draining = True
            size = len(data)
            if size:
                self.writer.write(data)
            del data  # The SDK copies the bytes into its own buffer.
            if eof:
                self.writer.write_eof()
            try:
                await self.writer.drain.aio()
            except self.errors.ConflictError:
                # Modal 1.7.1 reports a dropped exec stdin write as a
                # ConflictError, also used for server-side conflicts. Accept
                # only with an independent, concurrent normal process exit.
                async with asyncio.timeout(EXIT_RACE_SECONDS):
                    await self.exited.wait()
                return
            self.draining = False
            self.sent += size
            self.eof = eof

    async def finish(self, send):
        self.exited.set()
        if self.draining:
            # Either data or EOF may have an ACK or error still in flight.
            # Do not declare success without resolving that last write.
            _, pending = await asyncio.wait([send], timeout=DRAIN_ACK_SECONDS)
            require(not pending, "input_incomplete")
        else:
            # Stop a blocked producer immediately after verified guest exit.
            send.cancel()

    async def close(self):
        # Includes control loss before the process ID is acknowledged. Never
        # retry a failed drain. The SDK may retain the unacknowledged batch.
        if not self.exited.is_set() and not self.eof and not self.draining:
            with suppress(Exception):
                async with asyncio.timeout(0.25):
                    self.writer.write_eof()
                    await self.writer.drain.aio()


async def _output(reader, fd):
    sent = 0
    async for chunk in reader:
        require(isinstance(chunk, bytes), "output_incomplete")
        view = memoryview(chunk)
        while view:
            try:
                n = os.write(fd, view)
            except BlockingIOError:
                await _ready(fd, writing=True)
                continue
            require(n > 0, "output_incomplete")
            sent += n
            view = view[n:]
        await asyncio.sleep(0)
    return sent


async def _pump(category, operation, *args):
    try:
        return await operation(*args)
    except Exception:
        raise Failure(category) from None


async def transfer(process, pipes, stdin):
    source, output, error = pipes
    try:
        async with asyncio.TaskGroup() as tasks:
            send = tasks.create_task(_pump("input_incomplete", stdin.send, source))
            out = tasks.create_task(_pump("output_incomplete", _output, process.stdout, output))
            err = tasks.create_task(_pump("output_incomplete", _output, process.stderr, error))
            code = await process.wait.aio()
            # SDK 1.7.1 can turn a timeout into -1 and quiet stream EOF.
            require(number(code, 0, 255), "timeout" if code == -1 else "unknown")
            await stdin.finish(send)
    except BaseExceptionGroup as exc:
        raise exc.exceptions[0] from None
    return dict(
        exit_code=code, stdin_bytes=stdin.sent, stdin_eof=stdin.eof,
        stdout_bytes=out.result(), stderr_bytes=err.result(),
        stdout_eof=True, stderr_eof=True,
    )
