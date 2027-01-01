"""Offline tests for the real helper, using a fake of the public SDK."""
import asyncio
import json
import os
from pathlib import Path
import socket
import struct
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, Mock, patch


HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from aw_modal_helper import serve  # noqa: E402
from aw_modal_helper import protocol, provider, setup, streams  # noqa: E402


GENERATION = "a" * 32
SANDBOX = "sb-TEST"
PROCESS = "ex-" + "b" * 32
TAGS = {"aw-generation": GENERATION}
APP = dict(app="builder", app_id="ap-TEST")
RESOURCES = dict(cpu_milli=250, cpu_limit_milli=None, memory_mib=512, memory_limit_mib=None)
CREATE = dict(
    APP, image="im-TEST", resources=RESOURCES, workdir="/work",
    timeout=120, idle_timeout=25, block_network=True,
)
EXEC = dict(
    sandbox_id=SANDBOX, cwd="/work/dir", argv=["tool", "a b", "", ";$x", "é"],
    env={"MODE": "release"},
)
CANARY = "fixture-secret-canary"
PROFILE = f'[build]\ntoken_id="fixture"\ntoken_secret="{CANARY}"\n'


def frame(kind, **body):
    data = json.dumps(dict(
        version=1, operation_id="c" * 32, generation=GENERATION, type=kind, body=body,
    )).encode()
    return struct.pack(">I", len(data)) + data


def aio(value=None, *, effect=None):
    return SimpleNamespace(aio=AsyncMock(return_value=value, side_effect=effect))


async def iterate(*items):
    for item in items:
        yield item


class Errors:
    class NotFoundError(Exception):
        pass

    class AuthError(Exception):
        pass

    class ConflictError(Exception):
        pass

    class ServiceError(Exception):
        pass

    class InvalidError(Exception):
        pass

    class Other(Exception):
        pass

    PermissionDeniedError = AlreadyExistsError = TimeoutError = Other
    ConnectionError = ResourceExhaustedError = Other


class Helper(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.status = SimpleNamespace(state_name="ready", termination_reason_name=None)
        self.proc = SimpleNamespace(
            object_id=PROCESS, poll=aio(), wait=aio(0),
            stdin=SimpleNamespace(write=Mock(), write_eof=Mock(), drain=aio()),
            stdout=iterate(), stderr=iterate(),
        )
        self.sb = SimpleNamespace(
            object_id=SANDBOX, get_tags=aio(TAGS), status=aio(self.status),
            processes=SimpleNamespace(get=aio(self.proc)), exec=aio(self.proc),
            terminate=aio(), wait_until_ready=aio(), detach=aio(),
        )
        self.image = SimpleNamespace(object_id=CREATE["image"])
        self.app = SimpleNamespace(app_id=APP["app_id"])
        self.sdk = SimpleNamespace(
            App=SimpleNamespace(lookup=aio(self.app)),
            Image=SimpleNamespace(from_id=Mock(return_value=self.image)),
            Sandbox=SimpleNamespace(
                from_id=Mock(return_value=self.sb), create=aio(self.sb), from_name=aio(self.sb),
                list=SimpleNamespace(aio=Mock(return_value=iterate(self.sb))),
            ),
            exception=Errors,
        )
        self.enterContext(patch("aw_modal_helper.load_sdk", return_value=self.sdk))
        self.enterContext(patch.dict(os.environ, {"MODAL_ENVIRONMENT": "test"}, clear=True))
        self.loop = asyncio.get_running_loop()
        self.parent, self.child = socket.socketpair()
        self.parent.setblocking(False)
        self.child.setblocking(False)
        source, self.writer = os.pipe()
        self.stdout, output = os.pipe()
        self.stderr, error = os.pipe()
        pipes = [source, output, error]
        for fd in pipes:
            os.set_blocking(fd, False)
        self.server = asyncio.create_task(serve(self.child, pipes))
        await self.loop.sock_sendall(self.parent, frame("hello"))
        self.assertEqual(await self.receive("hello"), dict(helper="3", sdk="1.7.1"))

    async def asyncTearDown(self):
        self.parent.close()
        try:
            await asyncio.wait_for(self.server, 2)
        finally:
            self.child.close()
            for fd in (self.writer, self.stdout, self.stderr):
                if fd is not None:
                    os.close(fd)

    async def send(self, kind, **fields):
        await self.loop.sock_sendall(self.parent, frame(kind, **fields))

    async def receive(self, expected):
        async def read(n):
            data = b""
            while len(data) < n:
                part = await self.loop.sock_recv(self.parent, n - len(data))
                self.assertTrue(part)
                data += part
            return data

        async with asyncio.timeout(5):
            length, = struct.unpack(">I", await read(4))
            data = await read(length)
        self.assertNotIn(CANARY.encode(), data)
        message = json.loads(data)
        self.assertEqual(message["type"], expected)
        self.assertEqual(message["generation"], GENERATION)
        self.assertEqual(message["operation_id"], "c" * 32)
        self.assertEqual(message["version"], 1)
        return message["body"]

    async def test_create_gates_and_vm_settings(self):
        packet = frame("create", **CREATE)
        for i in range(0, len(packet), 13):
            await self.loop.sock_sendall(self.parent, packet[i:i + 13])
            await asyncio.sleep(0)
        self.assertEqual(await self.receive("prepared"), {})
        self.sdk.App.lookup.aio.assert_awaited_once_with(
            "builder", create_if_missing=False, environment_name="test",
        )
        self.sdk.Sandbox.create.aio.assert_not_awaited()
        await self.send("authorize", timeout=120)
        self.assertEqual(await self.receive("created"), dict(sandbox_id=SANDBOX))
        self.sdk.Sandbox.create.aio.assert_awaited_once_with(
            "/bin/sleep", "infinity", workdir="/work", app=self.app, image=self.image,
            tags=TAGS, name="aw-" + GENERATION, cpu=0.25, memory=512, runtime="vm",
            timeout=120, idle_timeout=25, block_network=True, include_oidc_identity_token=False,
        )
        self.sb.wait_until_ready.aio.assert_not_awaited()
        await self.send("recorded")
        self.assertEqual((await self.receive("state"))["state"], "ready")
        self.sb.wait_until_ready.aio.assert_awaited_once()
        self.assertEqual(await self.server, 0)

    async def test_enabled_network_reaches_sdk_without_changing_identity(self):
        await self.send("create", **dict(CREATE, block_network=False))
        await self.receive("prepared")
        await self.send("authorize", timeout=120)
        await self.receive("created")
        kwargs = self.sdk.Sandbox.create.aio.await_args.kwargs
        self.assertIs(kwargs["block_network"], False)
        self.assertIs(kwargs["include_oidc_identity_token"], False)
        await self.send("recorded")
        self.assertEqual((await self.receive("state"))["state"], "ready")

    async def test_create_requires_block_network_before_lookup(self):
        body = CREATE.copy()
        del body["block_network"]
        await self.send("create", **body)
        self.assertEqual(await self.receive("failure"), dict(category="protocol", stage="preflight"))
        self.sdk.App.lookup.aio.assert_not_awaited()

    async def test_duplicate_network_key_rejected_before_lookup(self):
        data = frame("create", **CREATE)[4:].replace(
            b'"block_network":', b'"block_network": false, "block_network":',
        )
        await self.loop.sock_sendall(self.parent, struct.pack(">I", len(data)) + data)
        self.assertEqual(await self.receive("failure"), dict(category="protocol", stage="preflight"))
        self.sdk.App.lookup.aio.assert_not_awaited()

    async def test_create_limits_use_tuples_and_preserve_fractional_cores(self):
        plan = dict(cpu_milli=1001, cpu_limit_milli=1003, memory_mib=128, memory_limit_mib=344064)
        await self.send("create", **dict(CREATE, resources=plan))
        await self.receive("prepared")
        await self.send("authorize", timeout=120)
        await self.receive("created")
        kwargs = self.sdk.Sandbox.create.aio.await_args.kwargs
        self.assertIsInstance(kwargs["cpu"], tuple)
        self.assertEqual(tuple(int(1000 * value) for value in kwargs["cpu"]), (1001, 1003))
        self.assertEqual(kwargs["memory"], (128, 344064))
        self.assertNotIn("resources", kwargs)
        await self.send("recorded")
        self.assertEqual((await self.receive("state"))["state"], "ready")

    async def test_rejected_resource_request_is_a_typed_create_failure(self):
        self.sdk.Sandbox.create.aio.side_effect = Errors.InvalidError(CANARY)
        await self.send("create", **CREATE)
        await self.receive("prepared")
        await self.send("authorize", timeout=120)
        self.assertEqual(await self.receive("failure"), dict(category="invalid", stage="create"))
        self.sdk.Sandbox.create.aio.assert_awaited_once()
        self.sb.wait_until_ready.aio.assert_not_awaited()

    async def test_legacy_create_rejected_before_lookup(self):
        legacy = dict(CREATE, cpu=0.25, memory_mib=512)
        del legacy["resources"]
        await self.send("create", **legacy)
        self.assertEqual(await self.receive("failure"), dict(category="protocol", stage="preflight"))
        self.sdk.App.lookup.aio.assert_not_awaited()

    async def test_duplicate_resource_key_rejected_before_lookup(self):
        data = frame("create", **CREATE)[4:].replace(b'"cpu_milli":', b'"cpu_milli": 250, "cpu_milli":')
        await self.loop.sock_sendall(self.parent, struct.pack(">I", len(data)) + data)
        self.assertEqual(await self.receive("failure"), dict(category="protocol", stage="preflight"))
        self.sdk.App.lookup.aio.assert_not_awaited()

    async def test_invalid_pair_rejected_before_lookup(self):
        await self.send("create", **dict(CREATE, resources=dict(RESOURCES, cpu_limit_milli=249)))
        self.assertEqual(await self.receive("failure"), dict(category="protocol", stage="preflight"))
        self.sdk.App.lookup.aio.assert_not_awaited()

    async def test_wrong_app(self):
        self.app.app_id = "ap-OTHER"
        await self.send("create", **CREATE)
        self.assertEqual(await self.receive("failure"), dict(category="ownership", stage="preflight"))
        self.sdk.Sandbox.create.aio.assert_not_awaited()

    async def test_failed_create_never_retries_or_leaks_sdk_error(self):
        self.sdk.Sandbox.create.aio.side_effect = Errors.AuthError(CANARY)
        await self.send("create", **CREATE)
        await self.receive("prepared")
        await self.send("authorize", timeout=120)
        self.assertEqual(await self.receive("failure"), dict(category="auth", stage="create"))
        self.sdk.Sandbox.create.aio.assert_awaited_once()

    async def test_recovery_requires_name_tags_and_unique_list(self):
        await self.send("recover", **APP)
        self.assertEqual((await self.receive("state"))["sandbox_id"], SANDBOX)
        self.sdk.Sandbox.from_name.aio.assert_awaited_once_with(
            "builder", "aw-" + GENERATION, environment_name="test", include_terminated=True,
        )
        self.sdk.Sandbox.list.aio.assert_called_once_with(app_id="ap-TEST", tags=TAGS)
        self.sdk.Sandbox.create.aio.assert_not_awaited()

    async def test_recovery_ambiguity(self):
        self.sdk.Sandbox.list.aio.return_value = iterate(self.sb, self.sb)
        await self.send("recover", **APP)
        self.assertEqual(await self.receive("failure"), dict(category="ownership", stage="recover"))
        self.sb.terminate.aio.assert_not_awaited()

    async def test_recover_expired_directly(self):
        self.status.state_name = "terminated"
        self.status.termination_reason_name = "idle_timeout"
        await self.send("recover", **APP)
        self.assertEqual((await self.receive("state"))["termination_reason"], "idle_timeout")
        self.sdk.Sandbox.list.aio.assert_not_called()

    async def test_missing_or_changed_tag_blocks_teardown(self):
        self.sb.get_tags.aio.return_value = {"aw-generation": "other"}
        await self.send("terminate", sandbox_id=SANDBOX)
        self.assertEqual((await self.receive("failure"))["category"], "ownership")
        self.sb.terminate.aio.assert_not_awaited()

    async def test_independent_terminal_confirmation(self):
        async def lost_response(wait):
            self.assertTrue(wait)
            self.status.state_name = "terminated"
            self.status.termination_reason_name = CANARY
            raise TimeoutError(CANARY)

        self.sb.terminate.aio.side_effect = lost_response
        await self.send("terminate", sandbox_id=SANDBOX)
        state = await self.receive("state")
        self.assertEqual(state["state"], "terminated")
        self.assertEqual(state["termination_reason"], "unknown")
        self.assertEqual(self.sdk.Sandbox.from_id.call_count, 2)

    async def test_unconfirmed_terminal_is_failure(self):
        await self.send("terminate", sandbox_id=SANDBOX)
        self.assertEqual(await self.receive("failure"), dict(category="not_ready", stage="terminate"))

    async def test_unconfirmed_stop_preserves_auth_category(self):
        self.sb.terminate.aio.side_effect = Errors.AuthError(CANARY)
        await self.send("terminate", sandbox_id=SANDBOX)
        self.assertEqual(await self.receive("failure"), dict(category="auth", stage="terminate"))
        self.assertEqual(self.sdk.Sandbox.from_id.call_count, 2)

    async def test_rejoin_without_exec_or_stream_replay(self):
        self.proc.poll.aio.return_value = 255
        await self.send("inspect", sandbox_id=SANDBOX, process_id=PROCESS)
        state = await self.receive("state")
        self.assertEqual((state["process_status"], state["exit_code"]), ("exited", 255))
        self.sb.processes.get.aio.assert_awaited_once_with(PROCESS, text=False)
        self.sb.exec.aio.assert_not_awaited()

    async def test_missing_process_is_not_a_completed_process(self):
        self.sb.processes.get.aio.side_effect = Errors.NotFoundError(CANARY)
        await self.send("inspect", sandbox_id=SANDBOX, process_id=PROCESS)
        state = await self.receive("state")
        self.assertEqual((state["process_status"], state["exit_code"]), ("missing", None))

    async def test_running_process_does_not_get_replayed(self):
        await self.send("inspect", sandbox_id=SANDBOX, process_id=PROCESS)
        state = await self.receive("state")
        self.assertEqual((state["process_status"], state["exit_code"]), ("running", None))
        self.sb.exec.aio.assert_not_awaited()

    async def test_rejoin_timeout_does_not_imply_exit(self):
        self.proc.poll.aio.return_value = -1
        await self.send("inspect", sandbox_id=SANDBOX, process_id=PROCESS)
        state = await self.receive("state")
        self.assertEqual((state["process_status"], state["exit_code"]), ("unknown", None))

    async def test_process_must_belong_to_the_expected_instance(self):
        self.proc.object_id = "ex-" + "d" * 32
        await self.send("inspect", sandbox_id=SANDBOX, process_id=PROCESS)
        self.assertEqual((await self.receive("failure"))["category"], "ownership")
        self.proc.poll.aio.assert_not_awaited()

    async def test_not_ready_never_executes(self):
        self.status.state_name = "terminating"
        await self.send("exec", **EXEC)
        self.assertEqual(await self.receive("failure"), dict(category="not_ready", stage="preflight"))
        self.sb.exec.aio.assert_not_awaited()

    def readiness_sequence(self, *states):
        self.sb.status.aio.side_effect = [
            SimpleNamespace(state_name=state, termination_reason_name=None) for state in states
        ]
        # Substitute only the provider's backoff, keeping the channel and test clock real.
        clock = self.enterContext(patch.object(provider, "asyncio", wraps=asyncio))
        clock.sleep = AsyncMock()
        return clock.sleep

    async def test_create_waits_for_status_to_catch_up_without_recreating(self):
        pause = self.readiness_sequence("starting", "ready")
        await self.send("create", **CREATE)
        await self.receive("prepared")
        await self.send("authorize", timeout=CREATE["timeout"])
        self.assertEqual(await self.receive("created"), dict(sandbox_id=SANDBOX))
        await self.send("recorded")
        self.assertEqual((await self.receive("state"))["state"], "ready")
        self.sdk.Sandbox.create.aio.assert_awaited_once()
        self.sb.wait_until_ready.aio.assert_awaited_once()
        pause.assert_awaited_once_with(0.2)

    async def test_resumed_startup_backs_off_only_while_starting(self):
        pause = self.readiness_sequence("created", "scheduled", *(["starting"] * 4), "ready")
        await self.send("ready", sandbox_id=SANDBOX)
        self.assertEqual((await self.receive("state"))["state"], "ready")
        self.assertEqual([call.args[0] for call in pause.await_args_list], [0.2, 0.4, 0.8, 1.6, 2, 2])
        self.sb.wait_until_ready.aio.assert_awaited_once()
        self.sdk.Sandbox.create.aio.assert_not_awaited()

    async def test_readiness_poll_stops_on_changed_ownership(self):
        self.readiness_sequence("starting", "ready")
        self.sb.get_tags.aio.side_effect = [TAGS, TAGS, {"aw-generation": "other"}]
        await self.send("ready", sandbox_id=SANDBOX)
        self.assertEqual(await self.receive("failure"), dict(category="ownership", stage="ready"))
        self.sb.status.aio.assert_awaited_once()

    async def test_readiness_poll_stops_on_termination(self):
        pause = self.readiness_sequence("scheduled", "terminated", "ready")
        await self.send("ready", sandbox_id=SANDBOX)
        self.assertEqual(await self.receive("failure"), dict(category="not_ready", stage="ready"))
        pause.assert_awaited_once()

    async def test_lost_parent_cancels_readiness_backoff(self):
        pause = self.readiness_sequence("starting", "ready")
        entered = asyncio.Event()

        async def wait(delay):
            entered.set()
            await asyncio.Future()

        pause.side_effect = wait
        await self.send("ready", sandbox_id=SANDBOX)
        await asyncio.wait_for(entered.wait(), 2)
        self.parent.close()
        self.assertEqual(await asyncio.wait_for(self.server, 2), 1)
        self.sb.status.aio.assert_awaited_once()
        self.sb.detach.aio.assert_awaited_once()

    async def test_lost_parent_during_readiness_cancels_task(self):
        started = asyncio.Event()

        async def hang(**kwargs):
            started.set()
            await asyncio.Future()

        self.sb.wait_until_ready.aio.side_effect = hang
        await self.send("ready", sandbox_id=SANDBOX)
        await asyncio.wait_for(started.wait(), 2)
        self.parent.close()
        self.assertEqual(await asyncio.wait_for(self.server, 2), 1)
        self.sb.detach.aio.assert_awaited_once()
        self.sb.terminate.aio.assert_not_awaited()

    async def execute(self):
        await self.send("exec", **EXEC)
        await self.receive("prepared")
        self.sb.exec.aio.assert_not_awaited()
        await self.send("authorize", timeout=35)
        self.assertEqual(await self.receive("exec_started"), dict(process_id=PROCESS))
        self.sb.exec.aio.assert_awaited_once_with(
            *EXEC["argv"], env=EXEC["env"], workdir=EXEC["cwd"], timeout=35, text=False, pty=False,
        )
        self.proc.wait.aio.assert_not_awaited()
        await self.send("recorded")

    async def test_binary_full_duplex_and_nonzero_exit(self):
        payload = bytes(range(256)) * 4107
        self.proc.stdout = iterate(payload)
        self.proc.stderr = iterate(payload[::-1])
        drained = asyncio.Event()

        async def drain():
            if self.proc.stdin.write_eof.called:
                drained.set()

        async def wait():
            await drained.wait()
            return 7

        self.proc.stdin.drain.aio.side_effect = drain
        self.proc.wait.aio.side_effect = wait
        await self.execute()

        def write():
            with os.fdopen(self.writer, "wb") as stream:
                self.writer = None
                stream.write(payload)

        def read(fd):
            with os.fdopen(fd, "rb", closefd=False) as stream:
                return stream.read()

        async with asyncio.TaskGroup() as tasks:
            tasks.create_task(asyncio.to_thread(write))
            stdout = tasks.create_task(asyncio.to_thread(read, self.stdout))
            stderr = tasks.create_task(asyncio.to_thread(read, self.stderr))
            reply = await self.receive("complete")
        self.assertEqual(stdout.result(), payload)
        self.assertEqual(stderr.result(), payload[::-1])
        chunks = [call.args[0] for call in self.proc.stdin.write.call_args_list]
        self.assertEqual(b"".join(chunks), payload)
        self.assertTrue(all(type(chunk) is bytes and len(chunk) <= streams.BATCH for chunk in chunks))
        self.assertEqual(reply, dict(
            exit_code=7, stdin_eof=True, stdout_eof=True, stderr_eof=True,
            stdin_bytes=len(payload), stdout_bytes=len(payload), stderr_bytes=len(payload),
        ))

    async def test_blocked_input_and_immediate_exit(self):
        await self.execute()
        state = await self.receive("complete")
        self.assertFalse(state["stdin_eof"])
        self.assertEqual(state["exit_code"], 0)
        self.assertEqual(os.read(self.stdout, 1), b"")
        self.assertEqual(os.read(self.stderr, 1), b"")

    async def test_empty_input_sends_eof_and_drains(self):
        os.close(self.writer)
        self.writer = None
        drained = asyncio.Event()

        async def drain():
            self.proc.stdin.write_eof.assert_called_once()
            drained.set()
            # The worker exits immediately while its ACK is in flight.
            await asyncio.sleep(0)

        async def wait():
            await drained.wait()
            return 0

        self.proc.stdin.drain.aio.side_effect = drain
        self.proc.wait.aio.side_effect = wait
        await self.execute()
        reply = await self.receive("complete")
        self.assertTrue(reply["stdin_eof"])
        self.assertEqual(reply["stdin_bytes"], 0)
        self.proc.stdin.write.assert_not_called()

    async def race_drain(self, error, *, late, eof, code):
        """Force the final data/EOF write to fail on either side of wait()."""
        writing = asyncio.Event()
        exited = asyncio.Event()

        async def drain():
            if eof and not self.proc.stdin.write_eof.called:
                return
            writing.set()
            if late:
                await exited.wait()
            raise error

        async def wait():
            await writing.wait()
            exited.set()
            return code

        async def output(data):
            await exited.wait()
            await asyncio.sleep(0)
            yield data

        self.proc.stdin.drain.aio.side_effect = drain
        self.proc.wait.aio.side_effect = wait
        self.proc.stdout = output(b"result")
        self.proc.stderr = output(b"log")
        os.write(self.writer, b"payload")
        if eof:
            os.close(self.writer)
            self.writer = None
        await self.execute()

    async def test_dropped_data_then_verified_early_exit_drains_both_outputs(self):
        await self.race_drain(Errors.ConflictError(CANARY), late=False, eof=False, code=7)
        self.assertEqual(await self.receive("complete"), dict(
            exit_code=7, stdin_eof=False, stdout_eof=True, stderr_eof=True,
            stdin_bytes=0, stdout_bytes=6, stderr_bytes=3,
        ))
        self.assertEqual(os.read(self.stdout, 8), b"result")
        self.assertEqual(os.read(self.stderr, 8), b"log")
        self.proc.stdin.write_eof.assert_not_called()
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_late_eof_conflict_keeps_only_acknowledged_bytes(self):
        self.enterContext(patch.object(streams, "BATCH", 4))
        await self.race_drain(Errors.ConflictError(CANARY), late=True, eof=True, code=0)
        self.assertEqual(await self.receive("complete"), dict(
            exit_code=0, stdin_eof=False, stdout_eof=True, stderr_eof=True,
            stdin_bytes=4, stdout_bytes=6, stderr_bytes=3,
        ))
        self.proc.stdin.write_eof.assert_called_once()
        self.assertEqual(self.proc.stdin.drain.aio.await_count, 2)

    async def test_late_transport_error_cannot_become_early_exit(self):
        await self.race_drain(Errors.ServiceError(CANARY), late=True, eof=False, code=0)
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_late_auth_error_during_eof_is_not_an_early_exit(self):
        await self.race_drain(Errors.AuthError(CANARY), late=True, eof=True, code=0)
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_late_broken_connection_is_not_an_early_exit(self):
        await self.race_drain(BrokenPipeError(CANARY), late=True, eof=True, code=0)
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))

    async def test_conflict_cannot_mask_provider_timeout(self):
        await self.race_drain(Errors.ConflictError(CANARY), late=False, eof=True, code=-1)
        self.assertEqual(await self.receive("failure"), dict(category="timeout", stage="stream"))

    async def test_server_conflict_without_confirmed_exit_is_bounded(self):
        self.enterContext(patch.object(streams, "EXIT_RACE_SECONDS", 0.05))

        async def hang():
            await asyncio.Future()

        self.proc.wait.aio.side_effect = hang
        self.proc.stdin.drain.aio.side_effect = Errors.ConflictError(CANARY)
        os.write(self.writer, b"payload")
        await self.execute()
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_unconfirmed_drain_after_exit_is_bounded(self):
        self.enterContext(patch.object(streams, "DRAIN_ACK_SECONDS", 0.05))
        writing = asyncio.Event()

        async def hang():
            writing.set()
            await asyncio.Future()

        async def wait():
            await writing.wait()
            return 0

        self.proc.wait.aio.side_effect = wait
        self.proc.stdin.drain.aio.side_effect = hang
        os.write(self.writer, b"payload")
        await self.execute()
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_local_closed_writer_is_not_a_remote_conflict(self):
        async def hang():
            await asyncio.Future()

        self.proc.wait.aio.side_effect = hang
        self.proc.stdin.write.side_effect = ValueError("Stdin is closed. Cannot write to it.")
        os.write(self.writer, b"payload")
        await self.execute()
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_not_awaited()

    async def test_closed_output_is_a_delivery_failure(self):
        os.close(self.stdout)
        self.stdout = None
        self.proc.stdout = iterate(b"payload")
        await self.execute()
        self.assertEqual(await self.receive("failure"), dict(category="output_incomplete", stage="stream"))

    async def test_sdk_timeout_is_not_exit_255(self):
        self.proc.wait.aio.return_value = -1
        await self.execute()
        self.assertEqual(await self.receive("failure"), dict(category="timeout", stage="stream"))

    async def test_lost_parent_during_blocked_output_and_stdin(self):
        self.proc.stdout = iterate(bytes(1024 * 1024))
        started = asyncio.Event()

        async def hang():
            started.set()
            await asyncio.Future()

        self.proc.wait.aio.side_effect = hang
        await self.execute()
        await asyncio.wait_for(started.wait(), 2)
        self.parent.close()
        self.assertEqual(await asyncio.wait_for(self.server, 2), 1)
        self.sb.terminate.aio.assert_not_awaited()

    async def test_input_failure_no_retry(self):
        self.proc.stdin.drain.aio.side_effect = OSError(CANARY)

        async def hang():
            await asyncio.Future()

        self.proc.wait.aio.side_effect = hang
        await self.execute()
        os.write(self.writer, b"partial input")
        self.assertEqual(await self.receive("failure"), dict(category="input_incomplete", stage="stream"))
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_duplicate_frame_keys(self):
        data = frame("ready", sandbox_id=SANDBOX)[4:].replace(b'"version":', b'"version": 1, "version":')
        await self.loop.sock_sendall(self.parent, struct.pack(">I", len(data)) + data)
        self.assertEqual((await self.receive("failure"))["category"], "protocol")
        self.sdk.Sandbox.from_id.assert_not_called()

    async def test_oversize_header_rejected_before_body(self):
        await self.loop.sock_sendall(self.parent, struct.pack(">I", protocol.MAX_FRAME + 1))
        self.assertEqual((await self.receive("failure"))["category"], "protocol")

    async def test_create_timeout_must_match_request(self):
        await self.send("create", **CREATE)
        await self.receive("prepared")
        await self.send("authorize", timeout=119)
        self.assertEqual((await self.receive("failure"))["category"], "protocol")
        self.sdk.Sandbox.create.aio.assert_not_awaited()

    async def test_mismatched_ack(self):
        await self.send("exec", **EXEC)
        await self.receive("prepared")
        await self.loop.sock_sendall(self.parent, frame("authorize", timeout=35).replace(
            GENERATION.encode(), b"d" * 32,
        ))
        self.assertEqual((await self.receive("failure"))["category"], "protocol")
        self.sb.exec.aio.assert_not_awaited()

    async def test_prequeued_ack_cannot_grant_permission(self):
        await self.loop.sock_sendall(self.parent, frame("exec", **EXEC) + frame("authorize", timeout=35))
        self.assertEqual((await self.receive("failure"))["category"], "protocol")
        self.sb.exec.aio.assert_not_awaited()

    async def test_recorded_ack_required_before_input(self):
        await self.send("exec", **EXEC)
        await self.receive("prepared")
        await self.send("authorize", timeout=35)
        await self.receive("exec_started")
        os.write(self.writer, b"unrecorded")
        await self.send("recorded", unexpected=True)
        self.assertEqual((await self.receive("failure"))["category"], "protocol")
        self.proc.stdin.write.assert_not_called()
        self.proc.wait.aio.assert_not_awaited()
        self.proc.stdin.write_eof.assert_called_once()
        self.proc.stdin.drain.aio.assert_awaited_once()

    async def test_lost_parent_before_recorded_attempts_bounded_eof(self):
        async def hang():
            await asyncio.Future()

        self.proc.stdin.drain.aio.side_effect = hang
        await self.send("exec", **EXEC)
        await self.receive("prepared")
        await self.send("authorize", timeout=35)
        await self.receive("exec_started")
        os.write(self.writer, b"unrecorded")
        self.parent.close()
        self.assertEqual(await asyncio.wait_for(self.server, 1), 1)
        self.proc.stdin.write.assert_not_called()
        self.proc.wait.aio.assert_not_awaited()
        self.proc.stdin.write_eof.assert_called_once()
        self.proc.stdin.drain.aio.assert_awaited_once()
        self.sb.detach.aio.assert_awaited_once()
        self.sb.terminate.aio.assert_not_awaited()

    async def test_lost_parent_during_pump_closes_stdin(self):
        started = asyncio.Event()

        async def wait():
            started.set()
            await asyncio.Future()

        self.proc.wait.aio.side_effect = wait
        await self.execute()
        await asyncio.wait_for(started.wait(), 2)
        self.parent.close()
        self.assertEqual(await asyncio.wait_for(self.server, 2), 1)
        self.proc.stdin.write_eof.assert_called_once()
        self.proc.stdin.drain.aio.assert_awaited_once()
        self.sb.terminate.aio.assert_not_awaited()


class InputBatches(unittest.IsolatedAsyncioTestCase):
    async def test_one_write_flushes_while_producer_holds_pipe_open(self):
        fd, writer = os.pipe()
        self.addCleanup(os.close, fd)
        self.addCleanup(os.close, writer)
        os.set_blocking(fd, False)
        os.write(writer, b"query")
        with patch.object(streams, "MAX_BATCH_SECONDS", 5):
            async with asyncio.timeout(1):
                self.assertEqual(await streams._batch(fd), (b"query", False))

    async def test_sustained_reads_fill_the_sdk_buffer(self):
        loop = asyncio.get_running_loop()
        now = loop.time()

        def read(fd, size):
            nonlocal now
            # 16 MiB in 128 ms, continuously readable well past 10 ms.
            now += 0.0005
            return b"x" * size

        with patch.object(loop, "time", lambda: now), patch.object(streams, "os", SimpleNamespace(read=read)):
            data, eof = await streams._batch(0)
        self.assertFalse(eof)
        self.assertEqual(len(data), 16 * 1024 * 1024)

    async def test_trickle_extends_idle_timer_but_has_a_deadline(self):
        loop = asyncio.get_running_loop()
        start = now = loop.time()
        available = True

        def read(fd, size):
            nonlocal available
            if now - start > 1:
                self.fail("trickle never flushed")
            if not available:
                raise BlockingIOError
            available = False
            return b"x"

        async def ready(fd):
            nonlocal now, available
            deadline = timers.call_args.args[0]
            self.assertAlmostEqual(deadline, min(start + 0.250, now + 0.010))
            now += 0.005
            available = True

        with (
            patch.object(loop, "time", lambda: now),
            patch.object(streams, "os", SimpleNamespace(read=read)),
            patch.object(streams, "_ready", ready),
            patch.object(asyncio, "timeout_at", wraps=asyncio.timeout_at) as timers,
        ):
            data, eof = await streams._batch(0)
        self.assertFalse(eof)
        self.assertIn(len(data), (51, 52))
        self.assertAlmostEqual(now - start, 0.250, delta=0.006)


class Validation(unittest.TestCase):
    def test_network_requires_literal_boolean(self):
        for value in (None, 0, 1, "true", "false", [], {}):
            with self.subTest(value=value), self.assertRaises(protocol.Failure):
                protocol.validate("create", dict(CREATE, block_network=value))

    def test_resource_schema(self):
        invalid = [None, [], True, dict(RESOURCES, cpu=1), dict(RESOURCES, vars={})]
        for field in RESOURCES:
            missing = RESOURCES.copy()
            del missing[field]
            invalid.append(missing)
            for value in (True, False, 1024.0, "1024", [1024], {}, -1, 0, 2**64):
                invalid.append(dict(RESOURCES, **{field: value}))
        for fields in (
            dict(cpu_milli=None), dict(memory_mib=None), dict(cpu_milli=124), dict(cpu_milli=64001),
            dict(memory_mib=127), dict(memory_mib=344065), dict(cpu_limit_milli=64001),
            dict(memory_limit_mib=344065), dict(cpu_limit_milli=249), dict(memory_limit_mib=511),
        ):
            invalid.append(dict(RESOURCES, **fields))
        for plan in invalid:
            with self.subTest(plan=plan), self.assertRaisesRegex(protocol.Failure, "^protocol$"):
                protocol.validate("create", dict(CREATE, resources=plan))

    def test_request_and_limit_dimensions_are_independent(self):
        for plan, expected in (
            (RESOURCES, (0.25, 512)),
            (dict(RESOURCES, cpu_limit_milli=250), ((0.25, 0.25), 512)),
            (dict(RESOURCES, memory_limit_mib=8192), (0.25, (512, 8192))),
            (dict(cpu_milli=125, cpu_limit_milli=64000, memory_mib=128, memory_limit_mib=128),
             ((0.125, 64.0), (128, 128))),
            (dict(RESOURCES, cpu_milli=64000, memory_mib=344064), (64.0, 344064)),
        ):
            with self.subTest(plan=plan):
                protocol.validate("create", dict(CREATE, resources=plan))
                self.assertEqual(provider.sdk_resources(plan), expected)

    def test_invalid_arguments(self):
        for changes in (dict(env={"MODAL_TOKEN_ID": "x"}), dict(env={"AW_NAME": "x"}),
                        dict(argv=["tool", "é" * 32768]), dict(argv=["bad\0"]),
                        dict(cwd="/work/.."), dict(sandbox_id="sx-persistent")):
            with self.subTest(changes=changes), self.assertRaises(protocol.Failure):
                protocol.validate("exec", dict(EXEC, **changes))

    def test_profile_and_permissions(self):
        with tempfile.TemporaryDirectory() as directory:
            profile = Path(directory) / "config.toml"
            profile.write_text(PROFILE)
            profile.chmod(0o600)
            setup.profile_file(profile, "build")
            with self.assertRaises(protocol.Failure):
                setup.profile_file(profile, "missing")
            for extra in ('server_url="https://fake"', 'environment="other"', "active=1"):
                profile.write_text(PROFILE + extra + "\n")
                with self.assertRaises(protocol.Failure):
                    setup.profile_file(profile, "build")
            profile.write_text(PROFILE)
            profile.chmod(0o644)
            with self.assertRaises(protocol.Failure):
                setup.profile_file(profile, "build")
            profile.chmod(0o600)
            alias = Path(directory) / "symlink"
            alias.symlink_to(profile)
            with self.assertRaises(OSError):
                setup.profile_file(alias, "build")

    def test_explicit_proxy_and_bypass(self):
        with patch.dict(os.environ, {"HTTPS_PROXY": "http://proxy.example"}, clear=True):
            setup.routing()
            self.assertEqual(os.environ["HTTPS_PROXY"], "http://proxy.example:80")
            os.environ["MODAL_DISABLE_API_PROXY"] = "1"
            with self.assertRaises(protocol.Failure):
                setup.routing()
            del os.environ["MODAL_DISABLE_API_PROXY"]
            os.environ["HTTPS_PROXY"] = "http://user:pass@proxy.example:8080"
            with self.assertRaises(protocol.Failure):
                setup.routing()


if __name__ == "__main__":
    unittest.main()
