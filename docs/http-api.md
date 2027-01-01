# HTTP API

[AW Gateway](../README.md) · [Documentation](README.md)

One `aw-gateway http` process serves two kinds of requests under `/api/v2`.
Both use the same listener, TLS settings and caller keys. A caller can use
either or both when granted access.

- **Container workspaces** use the same operations as the host CLI and
  SSH dispatch. Start a workspace, run a command or launch, open a PTY,
  inspect its state and stop or remove it. The target’s cleanup policy applies.
- **Managed builds** use a named profile. The service keeps a Podman guest
  or Modal sandbox for a sequence of uploads, commands and downloads. A job
  can outlive the client. See the [build workflow](guides/peer-builds.md)
  and [session routes](guides/peer-builds.md#http-client-reference).

## Choosing an interface

| Task | Host CLI | SSH to the Gateway host | HTTP client |
| --- | --- | --- | --- |
| Discover targets and launches | `targets`, `launches`, `launch show` | Same commands if enabled | [Workspace routes](#routes) |
| Manage a container by target and session ID | `up`, `status`, `stop`, `remove` | Same commands if enabled | [Workspace routes](#routes) |
| Run a command or named launch | `run`, `launch` | Same commands if enabled | [Wait](#wait), [detach](#detach) or [PTY](#interactive-terminal) |
| Open a shell | `shell` or `connect` | Interactive shell or `connect` | Start a shell in PTY mode |
| Transfer files | `cp` | SFTP or SCP through `connect` when allowed | Upload or download in a managed session |
| Follow a remote build after reconnecting | `logs`, `status` on a peer | Use the peer CLI on the client | [Operation receipts and output](guides/peer-builds.md#http-client-reference) |

SSH `connect` relays an SSH connection to a guest. HTTP terminals use the
runtime’s PTY support. Neither guest SSH nor a second listener is needed to
run a build. The HTTP workspace routes do not forward to peer targets.

## Start a read-only listener

In a private directory, generate a client key and print its digest. Keep
the key file on the client and put only the digest in the server configuration.

```sh
umask 077
openssl rand -hex 32 | tr -d '\n' > viewer.key
openssl dgst -sha256 viewer.key
```

Add the following to a copy of the [Gateway sample](../aw-gateway.sample.toml)
named `gateway.toml`. Replace the placeholder with the 64 lowercase hex
characters from the digest. This caller can list the sample target without
starting the container engine.

```toml
[http]
listen = "127.0.0.1:8080"
max_sessions = 1
max_lifetime = "1h"
idle_timeout = "10m"
command_timeout = "10m"

[http.callers.viewer]
token_hashes = ["<digest>"]
max_sessions = 1
workspace_targets = ["default"]
workspace_actions = ["targets"]
```

Validate and start the service.

```sh
aw-gateway --config ./gateway.toml config validate
aw-gateway --config ./gateway.toml http
```

From the directory containing the key, request the target list in another
terminal. The response includes `ok` and a `data` array with `default`.

```sh
printf 'Authorization: Bearer %s\n' "$(cat viewer.key)" |
  curl --fail --silent --show-error -H @- http://127.0.0.1:8080/api/v2/workspaces/targets
```

Press Ctrl+C to stop. Restart after configuration changes. Plan for any
managed builds to finish and collect their files before a restart.
If your log directory uses a context value, pass it at startup, for
example with `aw-gateway --context tenant=ops http`. Each workspace
request still supplies its own context.

## Authentication and permissions

Omitting `[http]` disables the listener. Only `config validate` and `http`
validate HTTP settings, so an invalid grant does not block local cleanup.
A listener outside loopback requires a certificate and private key in
`[http.tls]` as shown in the [server example](guides/peer-builds.md#configure-the-build-machine).
Clients verify the server and supply a bearer key. Client certificates are
unnecessary. Send one `Authorization: Bearer <key>` header per request.
[WebSocket attachment](#interactive-terminal) uses its single-use ticket.

`GET /api/v2/profiles` shows the authenticated caller’s grants. List multiple
`token_hashes` for key rotation under the same caller. Keep caller names
stable because the service tracks sessions by caller name and session ID.

- Grant `workspace_targets` and `workspace_actions` together. Use exact
  local container target names and actions from the table below.
  The configured default applies when granted, otherwise the first target
  listed for this caller is used. The CLI account’s saved default is ignored.
  Callers with the same target can see the same workspaces. Review mounts,
  host steps and all launches on that target. `run` permits arbitrary guest commands.
- Grant `profiles` for managed sessions. A build profile alone grants no
  workspace access. Use separate targets for the two kinds of work. The
  session quotas and deadlines apply to managed builds. Workspace commands
  follow the target’s normal runtime limits and [cleanup policy](lifecycle.md).

Each Gateway state directory supports one listener. If separate ports
previously distinguished viewers and operators, give them separate callers
on one listener. HTTP grants only govern HTTP requests. The Gateway account
can also manage containers through the CLI and enabled SSH actions. Keep
restricted SSH users on a separate account from a build service.

When upgrading, replace the old `[http.auth]` and `enabled_actions` fields
with caller grants. Move workspace requests from `/api/v1/` to
`/api/v2/workspaces/` and read the [updated errors](#errors).
Build session URLs stay under `/api/v2/sessions`. One standard binary
handles both. Remove `--features peer` from build scripts.

## Capacity and shutdown

The listener accepts 64 simultaneous HTTP connections. Up to 32 workspace
execution requests may wait for results, prepare terminals or submit
detached commands at once. This leaves room for management requests while
commands run. Up to 64 workspace queries and lifecycle operations may run
at once, including work finishing after a client disconnects.

The listener also allows up to 64 prepared or active terminals in total
and 64 WebSockets, including connections waiting for authentication.
These limits apply across callers. When an operation or WebSocket limit
is reached, the server returns HTTP 429. Retry after another operation
finishes. When all 64 HTTP connections are busy, new connections queue.

On shutdown Gateway refuses new workspace operations, cancels terminals
and gives waited commands two seconds to finish before cancelling them.
It allows up to 30 seconds for cleanup, including in-progress stops and
removals. If this times out, check workspace state with `status` and
`reconcile` and restart the listener to finish managed build recovery.

## Routes

| Method | Path | Action | Result |
| --- | --- | --- | --- |
| GET | `/api/v2/workspaces/targets` | `targets` | Configured container targets |
| GET | `/api/v2/workspaces/status?target=ubuntu` | `status` | One container's status |
| GET | `/api/v2/workspaces/status/all` | `status` | Managed containers in this context |
| POST | `/api/v2/workspaces/up` | `up` | Readiness |
| POST | `/api/v2/workspaces/stop` | `stop` | Container name and `stopped` |
| POST | `/api/v2/workspaces/remove` | `remove` | Container name and `removed` |
| GET | `/api/v2/workspaces/launches` | `launches` | Launch summaries |
| GET | `/api/v2/workspaces/launches/{name}` | `launch-show` | Launch definition |
| POST | `/api/v2/workspaces/launches/{name}/run` | `launch` | Execute a launch |
| POST | `/api/v2/workspaces/run` | `run` | Execute a command |
| GET | `/api/v2/workspaces/pty/{pty_id}` | Attach token | Upgrade to WebSocket |

Discovery, status and lifecycle success responses use HTTP 200 with
`ok` set to `true`. The `data` value is an array for `targets`,
`status/all` and `launches`, and an object for the other metadata and
lifecycle operations. The remaining routes use the responses below.

POST a JSON object with `Content-Type: application/json`. Unknown body
fields are rejected. Use `{}` for a lifecycle request with all fields
omitted. `up` cannot start a local SSH listener. Run that operation on the
host CLI. HTTP enforces container limits but omits resource selections
from discovery and status. Choose resources with
[local `up --var`](resources.md#container-resource-limits) before use.

## Sessions and context

`up`, `stop`, `remove` and `run` accept `target`, `session_id` and `context`.
Omit `target` to use the caller’s default. A launch chooses its own target and
accepts `session_id` and `context`. For a fixed container omit `session_id`.
For an ephemeral container use the same ID throughout a workflow. `up`,
`run` and launch execution can generate a fresh ID, but wait and detach
responses omit it. Targeted status, stop and remove require the ID.
See [session selection](cli.md#targets-and-sessions).

Pass [delegated context](configuration.md#delegated-context) with each
runtime request that needs it. For example, to start a fixed `repo` target
configured with `tenant` and `workspace`, POST to `/api/v2/workspaces/up`.

```json
{
  "target": "repo",
  "context": {"tenant": "acme", "workspace": "web"}
}
```

Use distinct keys and string values. Status requests use flattened query
parameters. The targeted route also accepts `session_id` for ephemeral
containers. `status/all` accepts only context parameters. Both reject
unknown or duplicate query keys.

```text
GET /api/v2/workspaces/status?target=repo&context.tenant=acme&context.workspace=web
GET /api/v2/workspaces/status/all?context.tenant=acme&context.workspace=web
```

## Run a command

The execution examples use the prepared `ubuntu` container from the
[launch example](launches.md#try-a-launch). Add the listener block to
that configuration with `workspace_targets = ["ubuntu"]` and
`workspace_actions = ["run", "launch"]`.
Restart the listener.
Send the following body to `POST /api/v2/workspaces/run` with the `run` action.
Supply `command` as a nonempty array of nonempty strings. The optional
`cwd` selects the guest working directory.

```json
{
  "target": "ubuntu",
  "cwd": "/tmp",
  "command": ["pwd"],
  "mode": "wait",
  "output": ["stdout", "stderr"],
  "output_format": {"stdout": "text"}
}
```

## Run a launch

With the `launch` action enabled, send this body to
`POST /api/v2/workspaces/launches/report/run`. The `report` launch supplies the
command and working directory policy.

```json
{
  "vars": {"project": "demo", "debug": true, "build": 3},
  "args": ["Tests passed"],
  "mode": "wait",
  "output": ["stdout"]
}
```

`vars` accepts strings, booleans and finite numbers. Nulls, arrays, objects,
duplicate variable names, undeclared variables, missing required inputs,
invalid types and unknown enum choices fail launch validation. `args` takes
an array of nonempty strings. Nonempty lists require `allow_args = true`.

## Wait

Both execution routes default to `mode = "wait"`. Gateway returns HTTP
200 for a completed command, even when `exit_code` is nonzero. Check it
before using the output. The `pwd` example returns

```json
{"ok": true, "mode": "wait", "exit_code": 0, "stdout": "/tmp\n", "stderr": ""}
```

`output` defaults to `["stdout", "stderr"]`. Select at least one stream
and list each at most once. Set `output_format` for selected streams only.
Use `text` (default) or `json`. Neither `detach` nor `pty` accepts `output`
or `output_format`. HTTP has no inherited-stdio `stream` mode.

For JSON output, a successfully decoded stream appears as `stdout_json`
or `stderr_json` in place of the corresponding text field.

```json
{
  "ok": true,
  "mode": "wait",
  "exit_code": 0,
  "stdout_json": {"status": "ok"}
}
```

If a stream requested as JSON is valid UTF-8 but not valid JSON, the response
still reports the completed command and returns the raw text stream with an
`output_errors` entry.

```json
{
  "ok": true,
  "mode": "wait",
  "exit_code": 1,
  "stdout": "not-json",
  "output_errors": {
    "stdout": {
      "format": "json",
      "code": "invalid_json",
      "message": "captured stdout is not valid JSON"
    }
  }
}
```

If a selected stream is not valid UTF-8, the response still reports the
completed command and omits only that stream, with an `invalid_utf8` entry in
`output_errors`.

Wait mode captures at most 4 MiB per selected stream. If stdout or stderr
exceeds that cap, the stream is truncated to the cap and the response includes
an `output_truncated` flag for that stream.

```json
{
  "ok": true,
  "mode": "wait",
  "exit_code": 0,
  "stdout": "...",
  "output_truncated": {"stdout": true}
}
```

If a direct client disconnects before the response completes, Gateway
cancels the operation, attempts bounded cleanup of the final command's
process tree inside the container and runs normal session cleanup.
Detection depends on the TCP connection or proxy delivering a close
or reset. Use detach mode if the operation must survive a disconnect.

## Detach

Set `mode` to `detach` to receive HTTP 202 after acceptance.

```json
{"ok": true, "mode": "detach", "status": "accepted", "operation_id": "abc123"}
```

HTTP 202 confirms acceptance only. Gateway runs the operation in the
background. The `operation_id` helps correlate failures in server logs.
There is no endpoint to retrieve the result or output later. Status shows
the effects on the container and its sessions. Gateway does not wait for
detached commands at shutdown. After a restart, use `status` and
`reconcile` to check for containers that still need cleanup.

## Interactive terminal

Set `mode` to `pty` and supply an initial terminal size. Set `cols` to
10–500 and `rows` to 2–300. Cell pixel dimensions are optional. For
example, POST this body to `/api/v2/workspaces/run`.

```json
{
  "target": "ubuntu",
  "command": ["/bin/bash"],
  "mode": "pty",
  "terminal": {"cols": 120, "rows": 34, "cell_width_px": 9, "cell_height_px": 18}
}
```

The POST authorizes the command or launch, waits for target readiness and
runs any launch steps. The final command waits for attachment. HTTP 201
includes a lease that expires in 30 seconds. Protect the returned token.

```json
{
  "ok": true,
  "mode": "pty",
  "status": "prepared",
  "pty_id": "pty_abc123",
  "attach_token": "awpt_example",
  "session_id": null,
  "attach_url": "/api/v2/workspaces/pty/pty_abc123"
}
```

For an ephemeral target, `session_id` contains the ID. For a fixed target
it is `null`.

1. Open a WebSocket to the same server using the returned `attach_url`.
   Send `{"type":"auth","token":"awpt_example"}` as the first text message
   within five seconds, using the actual attach token. A successful attach
   consumes the lease. Replay and multiple clients are unsupported.
2. Wait for the server's `ready` text message. It includes `session_id`,
   `target`, `target_mode` and `launch`. Exchange terminal bytes using
   binary messages. Limit each client input message to 256 KiB.
3. Send text controls such as `{"type":"resize","cols":100,"rows":30}`
   to update the terminal. The same dimensions and optional pixel fields
   apply. Each client text message may contain up to 64 KiB.
4. Normal completion sends an `exit` text message with `exit_code` and
   `outcome` (`success` or `failure`). WebSocket errors carry `type` set
   to `error`, a `code` and a `message`.

Sending `{"type":"close"}` or closing the WebSocket cancels foreground
execution. [Idle and workspace policies](lifecycle.md) decide whether the
container and workspace remain. Gateway shutdown also cancels active PTY
commands and expires prepared leases.

## Errors

Read `error` for the machine-readable code. Workspace handlers also return a message.

```json
{"ok": false, "error": "invalid_request", "message": "command must not be empty"}
```

| HTTP status | Gateway code |
| --- | --- |
| 400 | `invalid_request`, `invalid_mode`, `invalid_output`, `invalid_launch_var`, `invalid_launch_args` |
| 401 | `unauthorized` |
| 403 | `disabled_action` |
| 404 | `not_found` |
| 429 | `capacity` |
| 500 | `operation_failed` |
| 503 | `unavailable` |

An authentication failure returns `{"error":"unauthorized"}`.
For internal failures, consult the server logs for details. Handle HTTP
errors outside this envelope as well. The server rejects request bodies
larger than 2 MiB with HTTP 413 before the operation runs. A rejected
method or WebSocket upgrade can also produce a non-JSON response.
