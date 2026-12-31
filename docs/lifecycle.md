# Container lifecycle and recovery

[AW Gateway](../README.md) · [Documentation](README.md)

This page covers containers. For Modal, see the separate
[session and recovery rules](guides/modal.md#recover-interruption).

[Startup](#startup-and-shutdown-steps) · [Idle policy](#idle-policy) ·
[Workspace cleanup](#workspace-cleanup-and-cancellation) ·
[Recovery](#recovering-interrupted-cleanup) · [Diagrams](#lifecycle-diagrams)

## Core concepts

- A target is a named container configuration. Fixed targets reuse one
  container; ephemeral targets create one container per session id.
- A session is one gateway connection or invocation tracked for lifecycle,
  idle cleanup, and optional per-session workspace cleanup.
- A workspace is the host directory mounted or used as the session working
  area. Ephemeral targets may use a workspace path that includes
  `{session_id}`.
- `lifecycle_steps` are host hooks tied to start/stop phases. `host_steps` run
  on the host after agent readiness. `container_bootstrap_steps` run inside
  the container before the agent starts.
- OpenSSH `ForceCommand` makes host SSHD run the gateway instead of the user's
  shell. OpenSSH `ProxyCommand` lets a local SSH client tunnel through the
  authenticated host connection into container SSH.

## Startup and shutdown steps

Container targets inherit the default lifecycle, host and bootstrap steps.
Target entries use the same key as the default list (`phase + name` for
`lifecycle_steps`, `name` for `host_steps` and `container_bootstrap_steps`).
A same-key target entry replaces the inherited entry in place, while
`enabled = false` removes an inherited entry. New target-only entries append by
default and can specify one of `before = "name"` or `after = "name"`; lifecycle
ordering references are resolved only within the same phase.
As a convenience, a target lifecycle or host step entry that sets only
`timeout` inherits the missing fields from the matching default entry; any other
partial override must include the full replacement payload.

Use `lifecycle_steps` for host hooks tied to a lifecycle phase, including stop
and teardown phases. Use `host_steps` for post-start checks and setup that
should run after the container agent is ready and can report readiness.
Use `container_bootstrap_steps` for in-container setup after identity
preparation and before the agent starts.

| Step kind | Where | When |
| --- | --- | --- |
| `lifecycle_steps` | Host | `pre_start`, `post_start_host`, `pre_stop`, `post_stop` |
| `host_steps` | Host | After container agent readiness |
| `container_bootstrap_steps` | Container | After identity prep, before agent start |

To start agent-managed workloads after the host finishes its required
`post_start_host` steps, enable the following setting on the target. The
default is `false`. It requires an enabled agent, its control socket, and
agent readiness checking. It is incompatible with `local_ssh.readiness = "ssh_only"`.

```toml
[target_defaults.container_agent]
start_services_after_post_start_host = true
```

While held, the agent handles control requests and signals. Its `status`
reports `start_held = true` and `ready = false`. After the `post_start_host` phase finishes,
the Gateway waits up to 30 seconds for the control socket to answer, sends
`release_start` with the control token, and requires a positive acknowledgement.
With no steps configured, it proceeds directly to the socket. Release starts
service supervision (including dependency and user-marker waits), the relay,
the SSH bridge, and agent-owned idle cleanup. The Gateway then waits for
readiness before running `host_steps`. A required step failure, a control
timeout, or a rejected or unsupported release fails startup. The Gateway
stops a container it started on this attempt and removes it if
`remove_on_stop` is enabled.

The release lasts for the agent process's lifetime. On reuse, the Gateway
reruns the `post_start_host` steps and sends the release again.
A repeated release has no effect. A failed step on reuse fails the command
and leaves any running services in place. A restarted agent begins held
again. A container started outside the Gateway can wait indefinitely for the
next Gateway `up` to run the steps and release it. Control-socket shutdown
and SIGTERM both work during this wait.

Bootstrap steps run before the agent starts. Use them for setup only and
define workload processes as supervised services. The Gateway's host user is
trusted with the control token. Anyone holding that token with access to the
control socket can release the agent.

Lifecycle and host hook commands use `timeout = "60s"` by default. Set a larger
per-step `timeout` when a hook legitimately needs more time. The timeout uses
the same explicit units as other durations: `ms`, `s`, `m`, or `h`. Timed-out
required hooks fail the operation after the child process is killed and reaped;
timed-out optional hooks warn and continue. `host_steps.health_check` timeouts
are separate from the host step command timeout and default to `5s` for command,
TCP, and HTTP health checks.

```toml
[[target_defaults.lifecycle_steps]]
phase = "pre_start"
name = "ensure-workspace"
required = true
timeout = "60s"
command = ["/usr/bin/mkdir", "-p", "{workspace}"]

[[target_defaults.host_steps]]
name = "network-policy"
required = true
timeout = "30s"
command = ["/opt/site-policy/bin/network-policy", "add", "{container_pid}"]

[target_defaults.host_steps.health_check]
type = "command"
command = ["/opt/site-policy/bin/network-policy", "check", "{container_pid}"]
timeout = "5s"
```

## Idle policy

Choose a cleanup owner in the target's `idle_cleanup` table. A table with
no explicit owner or action defaults to `agent` and `exit_container`.
For a fixed, manually managed workspace set `stop_when_idle = false`
and use `owner = "none"` and `action = "none"` to override inherited cleanup.

| Owner | When cleanup runs |
| --- | --- |
| `gateway` | Requires `stop_when_idle = true` and `action = "exit_container"`. After the last session, Gateway waits `idle_grace` (default zero), checks for new sessions and preserved processes, then stops the container. `remove_on_stop` controls removal. |
| `agent` | The [container agent](services.md) checks every `poll_interval` (default `30s`) independently of `stop_when_idle`. Active SSH bridge streams, relay flows, session holds and `preserve_processes` reset the idle timer. After `idle_grace` (default `5m`) the agent can shut down or reap processes. |
| `none` | No automatic idle action from this policy. |

Only the agent supports `action = "reap_processes"`. Reaping is a dry run
unless the agent has `AW_CONTAINER_AGENT_ALLOW_PROCESS_REAP=1`. The
`reap_signal` default is `TERM`. Other choices are `INT`, `HUP` and `KILL`.
Set `reap_kill_after` to send `KILL` to matching survivors after a delay.
Without that setting there is no follow-up signal.

## Workspace cleanup and cancellation

Ephemeral targets can also opt into target workspace cleanup:

```toml
[targets.worker]
image = "ubuntu/dev"
mode = "ephemeral"
ephemeral_name = "worker-{session_id}"
stop_when_idle = true

[targets.worker.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}-{session_id}"
cleanup = "always"

[targets.worker.idle_cleanup]
# owner = "gateway" is required for workspace.cleanup.
owner = "gateway"
action = "exit_container"
```

`workspace.cleanup` accepts `never` (the default), `success`, or `always`.
Cleanup is supported only for ephemeral targets with a target-specific
`workspace.path` under an `aw-gateway` path component that references
`{session_id}`. The session ID must be at least three characters long and
appear in the final directory name. Cleanup also requires gateway-owned `exit_container` idle
cleanup with no `preserve_processes`, so the session workspace is not deleted
while the container is intentionally still alive. The gateway deletes only the
resolved workspace for that session after the session is done and after
container cleanup has completed or been attempted. Missing workspaces are
treated as success; cleanup failures are warnings and do not replace the
command or launch exit status. Unsafe deletion roots are refused before the
session runs (empty paths, `/`, the user home directory, paths missing the
current session id) and again before deletion (symlink roots). Control socket
runtime directories are managed by `[target_defaults.control_sockets]` or
`[targets.<name>.control_sockets]`, not by workspace
cleanup. Non-listen `up` remains a warm-up operation and does not trigger
workspace cleanup.

Foreground CLI commands (`run`, `shell`, `launch`) and SSH-dispatched
foreground sessions handle `SIGINT`, `SIGTERM`, and `SIGHUP` by canceling the
final runtime exec and continuing session cleanup. A signal during startup,
readiness, or launch setup leaves the remaining preparation, including all
remaining launch steps, running to completion; the final exec is then skipped.
Identity-token helper retrieval is the exception: it stops, and the container
is not created.
The caller receives the interrupted exit code (`128 + signal number`) when
cancellation completes successfully; operation errors, including setup
failures, remain errors. Cleanup still treats the interrupted session as
`Canceled`:
`workspace.cleanup = "success"` cleans after cancellation as well as success,
`always` also cleans after command/setup failure, and `never` preserves the
workspace.

The gateway releases its session marker and any agent session hold before
idle cleanup. For [recoverable sessions](#recovering-interrupted-cleanup),
the last session starts `idle_grace`. Gateway releases the lifecycle lock
while waiting, then rechecks the instance and sessions under the lock.
It holds the lock through normal teardown and workspace cleanup.
Sessions also share a lock keyed by the rendered workspace path. Automatic
cleanup, including rollback of a failed start, skips the directory while
another Gateway session uses that path, even under a different container
name. Each container can still stop when its own last session ends. If a
start overlaps deletion of the same workspace, retry it after cleanup.
Use separate paths for independent containers or set
`workspace.cleanup = "never"` if files need to outlive the last session.
Agent-owned cleanup instead follows the container agent's active-stream/session
accounting and idle policy. Fixed targets retain their configured idle policy
when a foreground command is interrupted.

A second handled signal during cancellation or interrupted cleanup exits
immediately with that signal's interrupted exit code. For CLI foreground
commands, stdin EOF or other teardown that ends runtime exec before a handled
signal follows the command's ordinary success/failure outcome. Closing an HTTP
PTY WebSocket instead cancels its exec; see [HTTP API](http-api.md).
`SIGKILL`, host failure, and immediate process death cannot complete in-process
cleanup. A surviving container agent can still apply its configured idle policy
after session holds close. With gateway-owned cleanup, use
[`reconcile`](#recovering-interrupted-cleanup) for recorded instances, or explicit `stop` or
`remove`, supplying `--session-id ID` for ephemeral targets. Explicit `remove`
also deletes the session workspace unless `workspace.cleanup = "never"`,
without the post-session active-marker check.

## Recovering interrupted cleanup

A running container with zero sessions is valid. A non-listening `up`
deliberately leaves it ready. If a launcher dies during a session or its
idle grace period, Gateway can finish the interrupted cleanup even when
the original caller stays down. Recovery is local to the host CLI.
Neither `status` nor the HTTP or SSH APIs trigger recovery.

```bash
# Replace worker with a target name from your configuration.
aw-gateway reconcile worker --dry-run
aw-gateway reconcile worker
aw-gateway reconcile --all --dry-run --json
aw-gateway reconcile --all --json
```

Specify exactly one target or `--all`. A target selects all of its recorded
sessions and contexts. `--all` covers the selected root configuration.
Supplying context restricts the selection to an exact match. Without it,
Gateway restores each complete recorded context, including required variables.
A dry run inspects state and may query the agent and preserved processes. It
leaves the records, grace clock and containers unchanged and runs no hooks.

Gateway records a pending cleanup in its private user state directory for
new ephemeral instances with `stop_when_idle = true`, `idle_cleanup.owner =
"gateway"` and `idle_cleanup.action = "exit_container"`. It records a
session launch before starting the runtime. Joining a warm container records
cleanup only after readiness succeeds. The creation label links this record
to the instance. Older containers without that label remain outside recovery.
Use one Gateway version, host, account, state directory, absolute config
path and runtime endpoint for each target. Finish sessions started by older
versions before enabling scheduled recovery. They lack the private locks,
and on macOS their process timestamps can depend on the local time zone.
Replacing the file behind a config symlink keeps its records accessible.
Keep the state directory outside all guest mounts.
Gateway skips tracking new instances when a configured mount overlaps
the private records or locks, or the runtime endpoint is unsupported.

Each admitted session holds its own open descriptor on a shared lock.
Disconnecting a client releases its hold when the associated operation
finishes. A detached operation retains its hold after the HTTP response.
If a process dies, the kernel releases its locks. When the last exit time is
unknown, the first recovery run that confirms inactivity starts `idle_grace`.
Run the command again after grace expires. A new session resets grace.
Non-listening `up` with no current sessions cancels pending cleanup. During a
session, `up` leaves the exit policy in place. There is no maximum guest age.

Gateway checks the original instance, current configuration, session locks,
live markers for that container, agent SSH activity and `preserve_processes`
under the lifecycle lock. The last check requires `/bin/sh` and `pgrep` when a
preservation list is configured. An unavailable SSH bridge status blocks
recovery. Targets without a bridge can still stop via the runtime if their
agent is unavailable. Outbound guest traffic does not keep a session open.
Gateway runs stop hooks and honors `shutdown_timeout` when stopping a running
instance. An already exited instance skips a new stop sequence. Both the
recorded and current policies must permit removal. Reconciliation preserves
workspace files and additional mounts even when normal cleanup uses `always`.
It reports this as deferred workspace cleanup. Review that directory
separately before deleting any data.

| Runtime | Recovery support |
| --- | --- |
| Native Linux Podman | Local store without a default remote connection. Stop and remove by full ID. |
| Docker | Local Unix socket or default context. Stop and remove by full ID. |
| Colima | Configured profile socket and full Docker ID. Start a stopped VM before retrying. |
| Apple Container | Preview only. The runtime uses a reusable name to address the container. |

The command reports each decision. `--json` returns `dry_run` and a
`results` array with identity, decision, reason, remaining grace in
milliseconds, stop and removal outcomes and workspace handling. Busy, active
and grace-pending records are normal skips. A failed probe, unconfirmed
absence, mismatched instance or failed required hook returns a nonzero
status. Check the reported instance and endpoint before retrying. Hooks
should tolerate retries. Gateway retries a pending `post_stop` hook unless
it needs `{container_pid}`. The host can reuse that PID. In that case, check
or complete the hook manually before clearing the record.

When the runtime rejects a start and inspection confirms absence, the
launcher retires the attempt and applies the configured failure cleanup.
If the launcher or runtime client dies before the runtime responds, a
container can still appear later. An initial negative lookup retains the
record. After confirming that creation has finished and the instance is
gone, use
`aw-gateway remove <target> --session-id <id>` with the same context to clear
that record. Explicit removal can also delete the session workspace under
the target's removal policy.

For unattended recovery, schedule the same command with a systemd user
timer on Linux or a launchd user job on macOS. Use the launcher's environment
and absolute paths for the binary and configuration. For example, a oneshot
service can run `aw-gateway --config /path/to/gateway.toml reconcile worker
--json` every minute. Choose an interval that allows for the additional
observation and grace delay. No scheduler is installed automatically.

## Lifecycle diagrams

### Container startup and readiness

Gateway performs these checks for container operations that need a ready
target. Configured hooks run under the Gateway account on the host.
Use `post_start_host` with the service hold described above when host
policy must be active before services start.

```mermaid
flowchart TD
    A[Resolve target, user and workspace] --> B[Acquire lifecycle lock]
    B --> C[Prepare state and check the core limit selection on reuse]
    C --> P[Write SSH and agent files, then prepare mounts]
    P --> D{Container state}
    D -- Missing --> E[Run pre_start, resolve required identity token and create]
    D -- Stopped --> F[Run pre_start and restart existing container]
    D -- Running --> G[Check labels, core limit selection, networking, resources and socket manifest]
    E --> G
    F --> G
    G --> H[Run post_start_host including on reuse]
    H --> I[Release held services and wait for agent control if required]
    I --> J[Probe exposed sockets and run host_steps]
    J --> K[Check configured control and SSH endpoints]
    K --> L[Recheck status and admit session]
```

### Managed SSH attach

This is the [generated SSH alias](ssh.md#connect-through-a-managed-host)
with a forced host command and a container SSH bridge. A plain interactive
login under `ForceCommand` follows the separate shell dispatch path.

```mermaid
sequenceDiagram
    participant C as SSH client
    participant H as Host sshd
    participant G as aw-gateway
    participant A as Container agent
    participant S as Container sshd
    C->>H: Authenticate to host via ProxyCommand
    H->>G: ForceCommand with requested connect action
    G->>G: Start or reuse container and check readiness
    G->>A: Open SSH bridge socket
    A->>S: Connect to container sshd
    C->>S: Authenticate to guest through the bridge
    S-->>C: Container SSH session
```

### HTTP API execution

See the [HTTP API](http-api.md) for the request formats, cancellation,
output limits and WebSocket attach protocol.

```mermaid
sequenceDiagram
    participant C as HTTP client
    participant G as aw-gateway http
    participant R as Container runtime
    C->>G: POST run or launch
    G->>G: Check authentication, action and input
    alt wait
        G->>R: Prepare target and run with disconnect cancellation
        G-->>C: 200 with exit code and selected output
    else detach
        G-->>C: 202 with operation ID
        G->>R: Run in background with session guard
    else pty
        G->>R: Prepare target and any launch steps
        G-->>C: 201 with terminal lease
        C->>G: Attach WebSocket and authenticate with lease token
        G->>R: Start final command in terminal
    end
```

### Last session exits

The [idle policy](#idle-policy) determines which process observes idle
time. A new session during grace can keep the container running.

```mermaid
flowchart TD
    A[Session ends] --> B{Active cleanup policy}
    B -- None --> C[Leave running]
    B -- Gateway --> D[Wait for grace and recheck session markers]
    D --> E{Busy or preserved?}
    E -- Yes --> C
    E -- No --> F[Stop or remove per policy]
    F --> G[Apply eligible workspace cleanup]
    B -- Agent --> H[Poll streams, sessions, flows and preserved processes]
    H --> I{Idle for grace period?}
    I -- No --> H
    I -- Exit policy --> J[Shut down supervised services and agent]
    I -- Reap policy --> K[Report or reap eligible processes]
    K --> H
```

### Local workstation listener

Local mode does not require host SSHD. The gateway can start a target and bind a
loopback-only listener for local SSH-compatible tools. Docker, Colima, and Apple
Container can use a published loopback container SSH port instead of a
host-visible Unix socket.

```mermaid
sequenceDiagram
    autonumber
    participant U as User
    participant G as aw-gateway up
    participant R as Container runtime
    participant A as aw-container-agent
    participant T as Local SSH tool

    U->>G: aw-gateway up <target> --json
    G->>R: Start or reuse target container
    alt socket backend
        A-->>G: SSH bridge socket ready
    else published_port backend
        R-->>G: Loopback SSH port ready
    end
    G-->>U: Print readiness JSON and generated SSH config path
    T->>G: Connect to loopback listener
    G-->>T: Proxy to container SSH endpoint
    U->>G: Ctrl-C or process exit
    G->>G: Apply configured idle cleanup policy
```
