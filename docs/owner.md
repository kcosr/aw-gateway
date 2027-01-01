# Exclusive owner sessions

[AW Gateway](../README.md) · [Documentation](README.md) · [Podman setup](guides/podman.md#prepare-an-owner-target) · [Docker setup](guides/docker.md#prepare-an-owner-target)

A local controller can keep a [worker on Modal](#modal-worker-sessions)
or share a container on a Linux host. On Podman and Docker, a worker
and interactive shells run side by side. The controller starts one
`aw-gateway owner` foreground process. Each guest process has its own Unix
stream. A shell waiting for a slow reader applies backpressure to that shell
while the worker continues on another connection. All processes still
share the guest's CPU, memory, PID limit, filesystem and network access.

## Configure the target

For Modal, follow [Run a live worker](guides/modal.md#run-a-live-worker)
and use the [worker protocol below](#modal-worker-sessions). The container
settings here apply to Podman and Docker.

Start with the [rootless Podman example](../examples/podman/gateway-owner.toml)
or the [rootful Docker example](../examples/docker/gateway-owner.toml).
Choose a fresh session ID for each container. Both engines require a local
Linux host, `mode = "ephemeral"`, `access.method = "runtime_exec"`,
a root agent with its control socket, and a non-root session identity matching
the Gateway user's UID and GID. Set `stop_when_idle` and `remove_on_stop` to
`true`. Choose Gateway-owned `exit_container` cleanup with zero grace and
no preserved processes.

Use a trusted image that runs the matching `aw-container-agent` as PID 1.
Gateway disables the engine’s init wrapper. Omit `--restart` and `--rm`. Keep the agent's entrypoint,
user and private PID namespace intact. Omit bootstrap, SSH and managed
services. The built-in [Access Flow relay](access-flow.md) can use
`access_flow_execution_context` and a deployment identity token. Configure
any site network or firewall policy before allowing the controller to run.

Set `owner_pty_slots` under `[targets.NAME]` to limit simultaneous terminals
in each guest. All PTY profiles share that limit. The default is 4 and
the range is 0 through 64. Set 0 to disable terminals. A target without
a PTY profile always reports 0. The worker has its own slot. When all
terminal slots are full, another terminal open returns `refused` and the
existing streams continue. Size the limit for the guest's resources.

Define one or more `[targets.NAME.owner_profiles.PROFILE]` tables. Each
table selects an executable and the data its caller may provide.

| Field | Contract |
| --- | --- |
| `argv` | Nonempty string array with an absolute executable path. The agent executes it directly. |
| `cwd` | Absolute guest directory. The agent rejects symlink components and `..`. |
| `env` | Static string map, default empty. The process starts with a cleared environment. |
| `allow_env` | Distinct environment keys a terminal caller may set or override, default empty. Keys starting with `AW_` are reserved throughout. |
| `pty`, `required` | Use `false`, `true` for a pipe or `true`, `false` for an interactive terminal. |

A later target or template replaces the entire profile map. Profile values
are literal. Keep executables and entry scripts outside guest-writable
mounts. Keep secrets out of profiles, command lines and context. Use a
worker's stdin protocol or allowlisted terminal environment keys. A shell
can read every value it receives.

Reserve a short, private `control_sockets.host_dir` ending in
`/{container_name}` or `/{runtime_id}`. Give each target and session its own
leaf outside guest mounts. Gateway keeps its socket, control token and session markers in this
0700 directory. Only the `g/` child is mounted for agent communication.
The host checks the peer PID against the running container before sending
control data. The agent checks the host identity and PID namespace. Treat
every process running under the Gateway host account as trusted.

## Start and verify

Run the following command from the controller with **piped stdin and stdout**.

```text
aw-gateway --config gateway.toml owner sandbox --session-id abc123
```

Gateway refuses to start or join a stopped or running instance. An owner
target also rejects ordinary commands, copies and named launches. The
local CLI prints one JSON line when the agent is ready, then holds the
session until shutdown. A typical reply has these fields.

```json
{"version":1,"endpoint":"/run/user/1000/aw-owner/sandbox-abc123/owner.sock","instance":"0123456789abcdef0123456789abcdef","pty_slots":4,"profiles":{"echo":"4c03d22eb600fae76db5d38401ee55b16ba33e2d286d332cda8a38cc0b963375","shell":"cfd043d04c1ccb21c8b96dd07f0f27e2801b8eb043ca00686a00ba0be22bf6b3"}}
```

Verify version 1, the private endpoint, the 32-character lowercase hex
instance ID and the expected profile digest before sending any credentials.
The announcement reports the effective limit in `pty_slots`. Local
`targets --json` reports it in `owner_pty_slots` alongside
`owner_profiles_sha256`. Changing the limit preserves each profile digest.
Pin each name and digest you use from a reviewed configuration. Adding an optional shell
leaves the worker digest unchanged. Verify the image, mounts and remaining
configuration separately.

Each digest is SHA-256 in lowercase hex over compact UTF-8 JSON of one
profile value without a trailing newline. Sort environment keys lexicographically. Each profile always includes `argv`, `cwd`, `env`,
`allow_env`, `pty` and `required` in that order, including defaults.
Preserve array order. The encoded map may occupy at most 32 KiB.

## Open a stream

Connect a new Unix stream socket to `endpoint` for each child. Send a
two-byte unsigned big-endian length followed by that many bytes of UTF-8
JSON. Complete the handshake within five seconds. A worker request needs
only the instance and profile.

```json
{"instance":"0123456789abcdef0123456789abcdef","profile":"echo"}
```

A PTY requires `size` as columns (2–240) and rows (1–80). It can supply
a directory at or below the configured `cwd` and allowlisted `env` entries.

```json
{"instance":"0123456789abcdef0123456789abcdef","profile":"shell","size":[80,24],"env":{"LANG":"C"},"cwd":"/work"}
```

An accepted connection starts with one JSON line such as
`{"instance":"0123456789abcdef0123456789abcdef","pid":3}`. Verify the
instance again and preserve any bytes read beyond the newline.

If the agent can confirm a PTY failed before launch, for example because
the requested directory disappeared, it returns a single line such as
`{"instance":"0123456789abcdef0123456789abcdef","refused":true}` and closes
the stream. Check the instance ID before keeping the worker and other
terminals running. A missing or malformed response leaves the outcome
uncertain. End the owner and verify removal before attempting more work.

Each subsequent frame starts with an unsigned one-byte tag followed by
an unsigned four-byte big-endian payload length and exactly that many bytes.

| Tag | Controller to child | Child to controller |
| --- | --- | --- |
| 1 | Input, 1–65,536 raw bytes | Output, up to 32,768 raw bytes. A PTY combines stdout and stderr. |
| 2 | PTY resize, two unsigned big-endian 16-bit values for columns and rows | Pipe stderr, up to 32,768 raw bytes |
| 3 | Pipe stdin EOF, empty payload, once | Final UTF-8 JSON with `code` and `signal` (number or null) and `cancelled` (boolean) |
| 4 | Cancel, empty payload | Unused |

For example, `01 00 00 00 02 61 0a` sends `a` and a line feed. Follow it
with `03 00 00 00 00` on the echo pipe and read through its final frame.
Keep the socket open until that frame. A socket half-close signals loss.
Pace terminal input. A terminal with a blocked reader accepts up to 1 MiB
of pending input or 4,096 queued input and resize frames. Exceeding either
limit cancels that terminal. An explicit cancel bypasses queued input.
Use terminal input (for instance byte `03` for Ctrl+C) to interrupt a
foreground program while retaining its shell.

## Modal worker sessions

Start `owner` with a [dedicated Modal target](guides/modal.md#run-a-live-worker)
and a fresh session ID. The controller still connects to a local Unix
socket. The CLI contacts Modal over the existing outbound helper channel.
The announcement adds `backend = "modal"`, `expires_unix_ms`,
`idle_timeout_seconds` and `exec_timeout_seconds`. Check those limits
before starting work. The remaining VM lifetime can shorten a worker's
budget. `pty_slots` is always zero.

Open one required worker at a time. The profile, instance, PID, binary
streams and explicit stdin EOF follow the same protocol as local workers.
Each open starts a separate provider exec and can take several seconds.
Concurrent opens, terminal sizes, custom working directories and environment
overrides are refused. Wait for the successful final frame before starting
another worker or handing back the owner.

Pace input and keep reading both output streams. Gateway allows 15 seconds
to finish each partial input frame or write it to the provider pipe. The
guest supervisor allows 20 seconds for a blocked write to worker stdin.
Either timeout ends the session. A queued cancel can wait behind a blocked
write. Quiet workers can stay connected through heartbeats until their
deadline. Provider idle expiry can occur before the local idle timer fires.

The guest supervisor closes worker stdin after tag 3 and allows 15 seconds
for exit. Only a zero exit with full stream delivery and provider-confirmed
stdin EOF permits another open. Cancellation, worker failure, lost input or
incomplete delivery ends the owner. Gateway attempts to terminate the VM
and requires a matching termination receipt for a clean handback.

If the host vanishes, the supervisor stops the worker process group
after 20 seconds without input or a Gateway heartbeat. A process that
created its own session can survive. The VM can still exist and accrue
charges. Run `stop` or `reconcile` with the original configuration to
confirm termination. An abandoned VM stays reserved until that confirmation.
All files disappear on termination.

## End and recover

A required worker must consume an explicit EOF and exit successfully.
Failure, cancellation or disconnection of that worker ends the guest. Closing a
terminal ends that terminal session. Programs that create a separate
session can survive until container removal.

A workspace is exclusive across session IDs. Use one Gateway state directory
and one local engine under the same user for any targets that can share a
workspace. Keep the workspace separate from other roots and additional
bind mounts. The reservation protects the exact directory. It does not
lock its parents, subdirectories or paths on another engine.
Gateway checks other Gateway containers in that store before granting
ownership, including containers that are still stopping. Stop any ordinary
guest using the same directory first. While the reservation is active or
pending recovery, a different target cannot start on that path or delete
its files with `remove`. Gateway cannot detect independent bind mounts or
other stores.

Gateway records the creation
before asking the engine to create the container and saves the full container
ID before starting it. After a crash, the workspace stays reserved until
cleanup of that creation is confirmed. Docker ownership binds recovery to
the local Unix socket and Docker engine ID. If the daemon changes, restore
the original engine and its configuration to verify removal. An empty
inventory from a new engine cannot release the reservation. If the original
engine is permanently lost, keep that workspace isolated and use a fresh
workspace until an operator can establish that the old guest is gone.

After all streams finish, write the single byte `01` to the owner's stdin
and wait for the CLI to exit. Exit zero confirms the agent accepted a
clean handback and Gateway verified removal. Handback with an active
worker or terminal fails. If normal teardown stalls, the agent exits
five seconds after handback. EOF alone signals loss. Agent or controller
loss ends the guest. If the host process dies before enrollment, an
unclaimed agent times out after 120 seconds. After any interruption,
verify container absence and zero sessions with `status --json`. Use the
same configuration and context with [reconcile](lifecycle.md#recovering-interrupted-cleanup)
or explicit `remove` to finish cleanup. If you remove the guest while
the owner is still live, Gateway can refuse to delete its files. Wait for
the owner to exit and check the workspace. Retry removal with the original
context if needed. Gateway keeps files when it cannot verify that context.

Drain existing owners before changing
their profiles, target settings or installed binaries.
