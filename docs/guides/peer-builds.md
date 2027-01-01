# Build on another Gateway

The standard Gateway binary includes the peer client and the [HTTP service](../http-api.md). Use `cargo build --locked --bin aw-gateway` when building from source.

Run one service with rootless Podman, [Modal](#build-on-modal) or both. Use the CLI from a machine with no container engine. Select a remote by its local target name. The service owns the guest, so closing the client leaves accepted work running. Each guest runs one command or transfer at a time.

## Configure the build machine

The example below uses rootless Podman on Linux.

Use a dedicated, unprivileged account with a private state directory and exclusive control of its build targets. Arrange disk quotas, CPU, memory and task limits before sharing the machine. The service caps session counts, time and retained output. It cannot impose a host disk quota.

Preload an offline image with a non-root account matching the host UID and GID. Include the build tools and Python 3.9 or later for copying. The image must support [Gateway's runtime exec model](podman.md). Replace the placeholders below, including the image digest, host paths and account names. The workspace must be a fresh directory per session outside Gateway's state directory.

```toml
schema_version = "1"
default_target = "build"

[runtime]
type = "podman"
program = "/usr/bin/podman"

[targets.build]
mode = "ephemeral"
ephemeral_name = "build-{session_id}"
image = "localhost/builder@sha256:<64 lowercase hex digits>"
access.method = "runtime_exec"
container_agent.enabled = false
container_user = "builder"
container_home = "/work"
identity = { bootstrap_user = "root", session_user = "builder", session_uid = "{uid}", session_gid = "{gid}", session_home = "/work", session_shell = "/bin/bash" }
network_enabled = false
session_env = { PATH = "/usr/bin:/bin", TMPDIR = "/tmp" }
workspace = { path = "/srv/aw-gateway/jobs/{session_id}", container_path = "/work", state_dir = ".aw-gateway", cleanup = "always" }
runtime.extra_run_args = ["--pull=never", "--read-only", "--security-opt=no-new-privileges", "--pids-limit=256"]
stop_when_idle = true
remove_on_stop = true
idle_cleanup = { owner = "gateway", action = "exit_container", idle_grace = "0s", preserve_processes = [] }

[launches.check]
target = "build"
command = ["/usr/bin/make", "--no-print-directory", "{var.suite}"]
cwd = "/work/src"

[launches.check.vars]
suite = { type = "enum", values = ["smoke", "full"], default = "smoke" }

[http]
listen = "192.0.2.10:9443"
max_sessions = 4
max_lifetime = "8h"
idle_timeout = "30m"
command_timeout = "2h"

[http.tls]
cert_chain = "/etc/aw-gateway/chain.pem"
private_key = "/run/secrets/server.key"

[http.callers.ci]
token_hashes = ["<SHA-256 digest of the client key, lowercase hexadecimal>"]
profiles = ["checks"]
max_sessions = 2

[http.profiles.checks]
target = "build"
launches = ["check"]
capabilities = ["upload", "download"]
```

Give each caller a separate, high-entropy bearer key. Hash its exact bytes without a trailing newline. Keep the key on the client in an owner-only file. The server accepts multiple digests per caller for rotation. It checks the caller on every request. TLS authenticates the server. Clients do not need certificates.

Profiles list the launches a caller can run. An exported launch fixes its target, absolute program and working directory. It can take enum or boolean variables. It cannot accept extra arguments, host steps or a launch environment. Gateway checks the merged policy, including inherited mounts and steps. **Uploading a Makefile grants the ability to run project code.** For a fixed report, use a separate profile with trusted inputs and no upload grant. Grant `run` explicitly to permit arbitrary guest commands. Leave secrets out of the image, target environment and build inputs.

Validate and start the service.

```sh
aw-gateway --config server.toml config validate
aw-gateway --config server.toml http
```

Use `workspace_targets` and `workspace_actions` on a caller only if it also needs access to [other local workspaces](../http-api.md#authentication-and-permissions). The listener and `config validate` check HTTP settings. Local CLI commands, SSH and cleanup still load a syntactically valid file with an invalid HTTP section.

## Configure the client

```toml
schema_version = "1"

[targets.farm]
kind = "peer"
endpoint = "https://build.example.test:9443"
profile = "checks"
token_file = "/run/secrets/farm"
trust = "system"
```

Use `custom` with an absolute `ca_file` for a private CA, or `system_plus_custom` to combine it with system roots. Use a literal loopback HTTP address such as `http://127.0.0.1:9443` with synthetic credentials for local tests. In that case omit `[http.tls]` on the server. HTTPS always verifies the server certificate.

Add a separate target for each endpoint and profile pair. For example, `farm-large` could use another profile on the same server, and `lab` could select `checks` on another server. Use `targets --json` to see configured destinations. A peer must be selected explicitly. Gateway never forwards an SSH request to a peer or retries on another server. Keep the destination with your session and operation IDs.

## Build on Modal

**Uploading to a Modal profile sends your files to Modal and can incur charges.**
Use a separate destination name so operators can see where their source goes.
The Gateway server makes the outbound provider connection. Only that server
needs the [Modal helper, profile and egress](modal.md). The client uses its
ordinary Gateway key. Use an image with an existing writable `/work`, Python
3.9 or later and the dependencies for an offline build.

On the server, start with the [Modal sample](../../aw-gateway.modal.sample.toml)
and its fixed target. Set the profile, controller paths and IDs as described
in the [setup guide](modal.md). Add the `[http]`, TLS and caller sections
from the Podman example. Grant the caller `profiles = ["hosted"]`. Add the
following launch and profile.

```toml
[launches.check]
target = "fixed"
command = ["/usr/bin/make", "--no-print-directory", "{var.suite}"]
cwd = "/work/src"
vars.suite = { type = "enum", values = ["smoke", "full"], default = "smoke" }

[http.profiles.hosted]
backend = "modal"
target = "fixed"
launches = ["check"]
capabilities = ["upload", "download"]
```

On the client, add this target and use `cloud` in place of `farm` in the
[build commands](#run-and-collect).

```toml
[targets.cloud]
kind = "peer"
backend = "modal"
endpoint = "https://build.example.test:9443"
profile = "hosted"
token_file = "/run/secrets/cloud"
trust = "system"
```

Both sides must opt into `backend = "modal"`. Each defaults to `podman`.
Gateway checks the selection at session creation and again before commands
and transfers. The server chooses fixed resources or the target's defaults.
The guest must have networking disabled. Keep copies and working directories
inside the configured `modal.workdir`. Each provider target's sandbox quota
applies across callers in addition to the peer limits.

The shorter of the service and target timeouts governs each operation.
[Modal reserves time for cleanup](modal.md) near the lifetime limit, so
collect results early. Preserve the service account, absolute configuration
path, state directory and Modal authority during recovery. An unreachable
provider can continue billing. Keep the service running to retry cleanup.
Check `cleanup_pending` before assuming termination. Never issue a replacement
for an operation whose outcome is unknown.

## Run and collect

Use a reviewed directory containing a Makefile with a `smoke` goal that produces `out/`. Choose fresh IDs. This Linux example uses the client configuration in its usual location.

```sh
sid="$(cat /proc/sys/kernel/random/uuid)"
op="$(cat /proc/sys/kernel/random/uuid)"
printf 'farm %s %s\n' "$sid" "$op"
aw-gateway up farm --session-id "$sid" --json
aw-gateway cp --session-id "$sid" --compress ./inputs farm:/work/src
aw-gateway launch check --peer farm --var suite=smoke --session-id "$sid" --operation-id "$op" --detach --json
aw-gateway logs farm --session-id "$sid" --operation-id "$op" --follow
aw-gateway status farm --session-id "$sid" --operation-id "$op" --json
aw-gateway cp --session-id "$sid" --compress farm:/work/src/out ./reports
aw-gateway stop farm --session-id "$sid"
```

- Use `aw-gateway status farm --all --json` to find live session IDs for your caller and this profile. Each entry shows its latest operation ID and deadline.
- Omit `--detach --json` to follow immediately. Following returns the command's exit code. Ctrl+C stops observation. For an interactive shell use a local target. Peer commands run with closed stdin.
- Collect reports even after a failed build. Use fresh destinations. `cp` supports filters and optional gzip inside AWCP1. Copies stay inside the workspace and exclude its private state. A download is published only after the receiver verifies the stream and the completed operation.
- To cancel the active operation, use `aw-gateway cancel farm --session-id "$sid" --operation-id "$op"`. **Cancellation discards that guest and its files.** A stale cancellation cannot interrupt the next job.
- A session has 256 operation slots. Its last 16 are reserved for downloads. The latest command retains up to 4 MiB and 4,096 chunks in memory. A gap reports the earliest retained byte. Resume with `logs ... --after N`. Save complete logs in a guest file if you need them.
- If submission loses its reply, check the same operation ID. An absent result can mean a request is still in flight. Never start a replacement automatically. For uploads the sender can verify the saved acknowledgment after a lost response.

## Recovery

`status` reports deadlines in Unix seconds. Reading status and output never extends a deadline. Stop, expiry and service restart discard the guest, files and output. Restart marks uncollected artifacts as `discarded_by_restart`. A previously recorded exit remains available for 24 hours after closure. An interrupted operation has status `unknown` if its exit was never recorded. Gateway retains a spent ID after the receipt expires. The journal accepts 100,000 distinct sessions over its lifetime. Use a new session for new work.

Gateway reports `command_timeout` when a command or transfer exceeds its time limit and `output_limit` if a command emits more than 1 GiB across both streams. In either case it removes the guest and then records the operation as cancelled. When Modal confirms that a command never started, Gateway reports `not_started` and marks the operation cancelled after removal. An uncertain launch still has status `unknown`. Avoid exit code 125 on Podman, which reserves it for runtime errors. Gateway treats that code on Podman as an unknown outcome and discards the guest. Modal returns a confirmed 125 as an ordinary command exit.

Only one service can hold the journal in the account's Gateway state directory. Preserve that directory across restarts. For Podman, the server records the guest's creation label and full ID before starting it. It releases capacity after it verifies removal of the original guest and directory. Cleanup retries while `cleanup_pending` is true. Restore the recorded runtime, workspace location and target if these changed.

If the service died during Podman creation, even an empty lookup can predate a late Podman process. Keep the slot reserved. Check the service log and include `podman ps --external` when inspecting the dedicated store. Resolve any storage-only residue with the host operator. If no guest ever appears, a host reboot settles whether the create process can still run. Restart Gateway with its original state to finish recovery. Never delete the journal to free a slot.

Managed build profiles support Podman and Modal. Docker, Colima and Apple Container support [workspace operations](../http-api.md#routes).

## HTTP client reference

The listener serves HTTP/1.1 under `/api/v2`. Send one
`Authorization: Bearer <key>` header on every request. Use JSON for control
messages up to 64 KiB. Use identity HTTP content encoding for all bodies.
Use 1–64 ASCII letters, digits, underscores or hyphens for each ID.

1. `GET /profiles` lists the caller's profile names, exported launch variables,
   grants, backend, guest networking and effective deadlines. A Modal
   profile also reports its fixed resource selection. The top-level
   `workspace_targets` and `workspace_actions` describe direct workspace access.
   `GET /sessions` lists live sessions for this caller. Filter with `?profile=checks`.
   Pages contain up to 128 entries ordered by session ID. When `next` is
   non-null, pass it as `after` with the same filter to read the next page.
   A terminated session remains accessible by ID until its receipt expires.
2. `PUT /sessions/{sid}` with `{"profile":"checks","backend":"podman"}`
   opens a session. Use `"backend":"modal"` for hosted profiles.
   An omitted backend requests Podman. A 202
   means startup is in progress. Repeat with the same caller, ID and profile
   to retrieve the existing session. An ended ID never creates a new guest.
3. Read `GET /sessions/{sid}` and wait for `state` to be `ready`.
   Verify `backend` and `profile` against your destination.
   Save its `instance` and `revision` with your new operation ID before
   submitting work. Each admitted command or transfer advances the revision.
4. `POST /sessions/{sid}/commands` returns 202 once admitted. Provide either
   a named launch as shown below or an `argv` array and optional absolute
   `cwd` for a profile that grants `run`.
5. Read `GET /sessions/{sid}/operations/{oid}` for the outcome. Check
   `status` and `exit_code`. A lost reply leaves the outcome uncertain
   until a receipt appears. Never resubmit automatically.
6. Send `DELETE /sessions/{sid}` to discard the guest. To discard only if
   a particular operation is still active, send
   `POST /sessions/{sid}/operations/{oid}/cancel`. Both require
   `If-Match: "<instance>"` with the quoted instance from the session.
   A 202 means cleanup is pending. Check for `terminated` before reusing
   capacity.

A named command request looks like this.

```json
{
  "instance": "f081c17770bf0b6cb7256d8a6d4159df",
  "revision": 1,
  "operation_id": "check-1",
  "launch": {"name": "check", "vars": {"suite": "smoke"}}
}
```

`GET /sessions/{sid}/operations/{oid}/output?after=0&follow=true` streams
binary frames. Omit `follow` for a bounded read. One follower may wait for
new output. Read a one-byte kind, an eight-byte offset and a four-byte
payload length, then at most 64 KiB of payload. Integers are unsigned and
big-endian. Kinds 1 and 2 carry stdout and stderr. Advance the shared offset
only by those consumed bytes. Kind 3 is a heartbeat, 4 carries final JSON,
5 reports a gap and 6 ends a bounded read. An offset older than the retained
tail returns 410 with the earliest offset in `base`. Request that offset
explicitly to skip the gap.

`POST /sessions/{sid}/upload` and `POST /sessions/{sid}/download` both
start with a four-byte big-endian size and up to 16 KiB of JSON containing
`instance`, `revision`, `operation_id`, absolute guest `path`, `basename`
and the booleans `compress` and `filtered`. Use the Gateway CLI for the
AWCP1 file format and filter encoding.

- Upload one complete AWCP1 member, optionally gzip-compressed. The sender
  applies any filters and sets `filtered` to false. Check the JSON receipt
  for exit code zero and matching hexadecimal `ack`.
- A filtered download request appends one length-prefixed filter packet
  of at most 4,096 bytes including its four-byte prefix. A download response
  uses frame kinds 1, 3 and 4. Publish only after verifying AWCP1 and the
  final success receipt.
- A busy session, stale instance or revision, or repeated operation ID
  can return 409. Check the session before taking further action. A 429
  reports a capacity limit. A 503 can mean that the service could not
  confirm the result.
