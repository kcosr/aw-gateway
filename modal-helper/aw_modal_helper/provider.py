"""One authorized operation against Modal's public Python SDK."""
import asyncio
from contextlib import suppress
import math
import os

from .protocol import number, process_id, require, sandbox_id
from .streams import Stdin, transfer


STATES = {"created", "scheduled", "starting", "ready", "terminating", "terminated"}
REASONS = {
    "exited", "failed", "start_failed", "user_terminated", "preempted",
    "memory_contention", "memory_thrashing", "memory_limit", "timeout",
    "idle_timeout", "platform_error", "security_policy", "spend_limit",
    "app_stopped", "scheduling_timeout",
}


def _cores(milli):
    # SDK 1.7.1 truncates int(1000 * cpu), which rounds 1.001 down to 1000.
    cores = milli / 1000
    if int(1000 * cores) < milli:
        cores = math.nextafter(cores, math.inf)
    require(int(1000 * cores) == milli, "invalid")
    return cores


def sdk_resources(plan):
    """Translate an already validated plan into the SDK's scalar or tuple inputs."""
    cpu = _cores(plan["cpu_milli"])
    if plan["cpu_limit_milli"] is not None:
        cpu = (cpu, _cores(plan["cpu_limit_milli"]))
    memory = plan["memory_mib"]
    if plan["memory_limit_mib"] is not None:
        memory = (memory, plan["memory_limit_mib"])
    return cpu, memory


class Request:
    def __init__(self, sdk, channel):
        self.sdk = sdk
        self.channel = channel
        self.name = "aw-" + channel.generation
        self.tags = {"aw-generation": channel.generation}
        self.environment = os.environ["MODAL_ENVIRONMENT"]
        self.handles = []
        self.stdin = None
        self.stage = "preflight"

    async def close(self):
        if self.stdin is not None:
            await self.stdin.close()
        for handle in self.handles:
            with suppress(Exception):
                async with asyncio.timeout(0.25):
                    await handle.detach.aio()

    async def _verified_state(self, sandbox, expected_id, process=None):
        actual = sandbox.object_id
        require(sandbox_id(actual) and actual == expected_id, "ownership")
        require(await sandbox.get_tags.aio() == self.tags, "ownership")
        status = await sandbox.status.aio()
        state = status.state_name
        require(state in STATES, "unknown")
        reason = None
        if state == "terminated":
            reason = status.termination_reason_name
            if reason is not None and reason not in REASONS:
                reason = "unknown"
        command, code = "none", None
        if process is not None and state == "ready":
            try:
                proc = await sandbox.processes.get.aio(process, text=False)
                require(proc.object_id == process, "ownership")
                observed = await proc.poll.aio()
                if observed is None:
                    command = "running"
                elif number(observed, 0, 255):
                    command, code = "exited", observed
                else:
                    command = "unknown"
            except self.sdk.exception.NotFoundError:
                command = "missing"
        return dict(
            sandbox_id=actual, state=state, termination_reason=reason,
            process_status=command, exit_code=code,
        )

    async def _lookup(self, body):
        app = await self.sdk.App.lookup.aio(
            body["app"], environment_name=self.environment, create_if_missing=False,
        )
        require(app.app_id == body["app_id"], "ownership")
        return app

    async def _recover(self, body):
        app = await self._lookup(body)
        found = await self.sdk.Sandbox.from_name.aio(
            body["app"], self.name, environment_name=self.environment, include_terminated=True,
        )
        self.handles.append(found)
        state = await self._verified_state(found, found.object_id)
        if state["state"] != "terminated":
            seen = False
            async for candidate in self.sdk.Sandbox.list.aio(app_id=app.app_id, tags=self.tags):
                self.handles.append(candidate)
                require(not seen and candidate.object_id == found.object_id, "ownership")
                seen = True
            require(seen, "ownership")
        return state

    def _open(self, identifier):
        handle = self.sdk.Sandbox.from_id(identifier)
        self.handles.append(handle)
        return handle

    async def _terminate(self, sandbox, identifier):
        state = await self._verified_state(sandbox, identifier)
        stop_error = None
        if state["state"] != "terminated":
            # Leave room within the controller's independent stop budget
            # for confirmation, including when the wait itself times out.
            try:
                async with asyncio.timeout(15):
                    await sandbox.terminate.aio(wait=True)
            except Exception as exc:
                # A timeout or lost response alone never establishes teardown.
                stop_error = exc
        fresh = self._open(identifier)
        state = await self._verified_state(fresh, identifier)
        if state["state"] != "terminated" and stop_error is not None:
            raise stop_error
        require(state["state"] == "terminated", "not_ready")
        return state

    async def _ready(self, sandbox, identifier):
        require(sandbox.object_id == identifier and sandbox_id(identifier), "ownership")
        require(await sandbox.get_tags.aio() == self.tags, "ownership")
        # Rust enforces the original absolute startup deadline across restarts.
        await sandbox.wait_until_ready.aio(timeout=300)
        # The command router can report ready before the status API catches up.
        # Recheck ownership on each poll under the same controller deadline.
        delay = 0.2
        state = await self._verified_state(sandbox, identifier)
        while state["state"] in {"created", "scheduled", "starting"}:
            await asyncio.sleep(delay)
            delay = min(2, delay * 2)
            state = await self._verified_state(sandbox, identifier)
        require(state["state"] == "ready", "not_ready")
        return state

    async def _create(self, body, app, image, cpu, memory):
        sandbox = await self.sdk.Sandbox.create.aio(
            "/bin/sleep", "infinity",
            app=app, name=self.name, tags=self.tags, image=image,
            runtime="vm", cpu=cpu, memory=memory,
            timeout=body["timeout"], idle_timeout=body["idle_timeout"],
            workdir=body["workdir"], block_network=body["block_network"],
            include_oidc_identity_token=False,
        )
        self.handles.append(sandbox)
        require(sandbox_id(sandbox.object_id), "ownership")
        return sandbox

    async def _exec(self, body, sandbox, timeout):
        proc = await sandbox.exec.aio(
            *body["argv"], env=body["env"], workdir=body["cwd"],
            timeout=timeout, text=False, pty=False,
        )
        self.stdin = Stdin(proc.stdin, self.sdk.exception)
        require(process_id(proc.object_id), "unknown")
        return proc

    async def run(self, kind, body, pipes):
        channel = self.channel
        if kind == "create":
            cpu, memory = sdk_resources(body["resources"])
            app = await channel.guard(self._lookup(body))
            image = self.sdk.Image.from_id(body["image"])
            require(image.object_id == body["image"], "ownership")
            timeout = await channel.authorize()
            require(timeout == body["timeout"])
            self.stage = "create"
            sandbox = await channel.guard(self._create(body, app, image, cpu, memory))
            await channel.record("created", sandbox_id=sandbox.object_id)
            self.stage = "ready"
            return await channel.guard(self._ready(sandbox, sandbox.object_id))
        if kind == "recover":
            self.stage = "recover"
            return await channel.guard(self._recover(body))

        identifier = body["sandbox_id"]
        sandbox = self._open(identifier)
        if kind == "exec":
            state = await channel.guard(self._verified_state(sandbox, identifier))
            require(state["state"] == "ready", "not_ready")
            timeout = await channel.authorize()
            self.stage = "exec"
            proc = await channel.guard(self._exec(body, sandbox, timeout))
            await channel.record("exec_started", process_id=proc.object_id)
            self.stage = "stream"
            return await channel.guard(transfer(proc, pipes, self.stdin))

        self.stage = kind
        if kind == "inspect":
            return await channel.guard(self._verified_state(sandbox, identifier, body["process_id"]))
        if kind == "terminate":
            return await channel.guard(self._terminate(sandbox, identifier))
        require(kind == "ready")
        return await channel.guard(self._ready(sandbox, identifier))
