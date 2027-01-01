# HTTP API

[AW Gateway](../README.md) · [Documentation](README.md)

This page covers the standard build. The experimental peer build serves
the [session API](guides/peer-builds.md#http-client-reference) instead.

The optional HTTP listener serves container operations. Use JSON requests
for discovery, lifecycle management and execution. Interactive terminals
also use a WebSocket. Modal sessions and launches are local CLI only.

- [Start a read-only listener](#start-a-read-only-listener)
- [Authentication and permissions](#authentication-and-permissions)
- [Routes](#routes)
- [Sessions and context](#sessions-and-context)
- [Run a command](#run-a-command) or [a launch](#run-a-launch)
- [Wait](#wait), [detach](#detach) or [open a terminal](#interactive-terminal)
- [Errors](#errors)

## Start a read-only listener

On a trusted, single-user host, add this block to a private copy of the
[Gateway sample](../aw-gateway.sample.toml) named `gateway.toml`.
Only local target discovery is enabled. It needs no container engine.
Any client able to reach the socket can read this data.

```toml
[http]
enabled = true
listen = "127.0.0.1:8080"
enabled_actions = ["targets"]

[http.auth]
type = "none"
```

Validate the file and leave the server running.

```sh
aw-gateway --config ./gateway.toml config validate
aw-gateway --config ./gateway.toml http
```

In another terminal, request the configured targets.

```sh
curl --fail --silent --show-error http://127.0.0.1:8080/api/v1/targets
```

Expect `ok: true` and a `data` array containing the sample target `default`.
Press Ctrl+C in the first terminal to stop the server. Restart it after
any config change, including edits to targets, launches or authentication.
The listener uses one configuration snapshot from startup.

## Authentication and permissions

The listener defaults to disabled, `127.0.0.1:8080`, no authentication and
an empty action list. `aw-gateway http` exits nonzero with `http listener is
disabled in config` unless enabled. Use one IP address and port, such as
`127.0.0.1:8080` or `[::1]:8080`. An enabled listener requires at least one
entry in `http.enabled_actions`.

Use bearer authentication on shared hosts and before granting command or
lifecycle actions. It is required for non-loopback listeners. Replace the
`[http.auth]` block with the following and substitute a private random token.
Keep the file readable only by the account running Gateway.

```toml
[http.auth]
type = "bearer"
token = "replace-with-a-private-random-token"
```

Send `Authorization: Bearer <token>` on every JSON request. Use printable
ASCII suitable for a header. The configured token must be nonempty, on one
line and at most 4096 bytes. The [WebSocket attach](#interactive-terminal)
uses a separate single-use token. Gateway does not terminate TLS. Keep
traffic on loopback or protect it with a TLS-terminating reverse proxy and
restrict direct access to the listener.

Use the [action column](#routes) to grant only the operations clients need.
All authorized callers share the server account's authority for those
actions. `run` permits arbitrary guest commands. A `launch` may also invoke
configured host steps. Review the target, its mounts and its launches.
SSH permissions are separate. SSH attachment, key management, default
selection, `shell`, `cp` and `reconcile` have no HTTP endpoints.

## Routes

| Method | Path | Action | Result |
| --- | --- | --- | --- |
| GET | `/api/v1/targets` | `targets` | Configured container targets |
| GET | `/api/v1/status?target=ubuntu` | `status` | One container's status |
| GET | `/api/v1/status/all` | `status` | Managed containers in this context |
| POST | `/api/v1/up` | `up` | Readiness |
| POST | `/api/v1/stop` | `stop` | Container name and `stopped` |
| POST | `/api/v1/remove` | `remove` | Container name and `removed` |
| GET | `/api/v1/launches` | `launches` | Launch summaries |
| GET | `/api/v1/launches/{name}` | `launch-show` | Launch definition |
| POST | `/api/v1/launches/{name}/run` | `launch` | Execute a launch |
| POST | `/api/v1/run` | `run` | Execute a command |
| GET | `/api/v1/pty/{pty_id}` | Attach token | Upgrade to WebSocket |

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
An omitted target uses the default. A launch chooses its own target and
accepts `session_id` and `context`. For a fixed container omit `session_id`.
For an ephemeral container use the same ID throughout a workflow. `up`,
`run` and launch execution can generate a fresh ID, but wait and detach
responses omit it. Targeted status, stop and remove require the ID.
See [session selection](cli.md#targets-and-sessions).

Pass [delegated context](configuration.md#delegated-context) with each
runtime request that needs it. For example, to start a fixed `repo` target
configured with `tenant` and `workspace`, POST to `/api/v1/up`.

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
GET /api/v1/status?target=repo&context.tenant=acme&context.workspace=web
GET /api/v1/status/all?context.tenant=acme&context.workspace=web
```

## Run a command

The execution examples use the prepared `ubuntu` container from the
[launch example](launches.md#try-a-launch). Add the listener block to
that configuration with bearer auth and `enabled_actions = ["run", "launch"]`.
Restart the listener.
Send the following body to `POST /api/v1/run` with the `run` action.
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
`POST /api/v1/launches/report/run`. The `report` launch supplies the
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
the effects on the container and its sessions.

## Interactive terminal

Set `mode` to `pty` and supply an initial terminal size. Set `cols` to
10–500 and `rows` to 2–300. Cell pixel dimensions are optional. For
example, POST this body to `/api/v1/run`.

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
  "attach_url": "/api/v1/pty/pty_abc123"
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

Gateway JSON errors use this envelope.

```json
{"ok": false, "error": {"code": "invalid_request", "message": "command must not be empty"}}
```

| HTTP status | Gateway code |
| --- | --- |
| 400 | `invalid_request`, `invalid_mode`, `invalid_output`, `invalid_launch_var`, `invalid_launch_args` |
| 401 | `unauthorized` |
| 403 | `disabled_action` |
| 404 | `not_found` |
| 500 | `operation_failed` |

Validation and authorization errors include client-facing messages.
For internal failures, consult the server logs for details. Handle HTTP
errors outside this envelope as well. The server rejects request bodies
larger than 2 MiB with HTTP 413 before the operation runs. A rejected
method or WebSocket upgrade can also produce a non-JSON response.
