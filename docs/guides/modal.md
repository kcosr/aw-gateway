# Ephemeral builds on Modal

[AW Gateway](../../README.md) · [Documentation](../README.md)

Use one [Modal Sandbox](https://modal.com/docs/guide/sandboxes) as a
scratch disk and build machine for a job. Use `up` to provision a build VM.
Commands run in the foreground with separate binary stdin, stdout and
stderr. A successful build or an ordinary nonzero exit leaves the VM
available for edits. `stop` and `remove` both terminate it and discard all
files. Start the next job with a fresh session ID and new source upload.

Choose a size once with `up --var`. A target can have fixed resources,
operator-approved menus or both. If you used the earlier Modal preview,
[drain it before upgrading](#upgrade-or-roll-back-a-preview-controller).

## Prepare a controller

1. Reserve an environment and a deployed App with trusted, exclusive
   writers. Use a dedicated service user and set provider spending limits.
   Record the environment, App name and App ID. Gateway looks up the
   existing App by name in that environment and verifies its ID.
2. Build a reusable [Modal Image](https://modal.com/docs/guide/images)
   separately and record its immutable `im-` ID. Include a writable
   working directory, `/bin/sleep infinity`, your build tools and
   offline dependencies. Avoid an overriding entrypoint. The sample
   expects `make`, an existing `/work`, Python 3.9+ and a Makefile in the
   uploaded tree. Leave `/work/src` absent so `cp` can publish it.
3. Follow the [helper installation and private profile instructions](../../modal-helper/README.md).
   The Modal package includes Python 3.12, the SDK and the helper.
   Keep the package outside guest mounts and omit `[modal].helper`.
   If you install a standalone helper, set its absolute executable path
   instead. Gateway never falls back from an explicit path.
4. Copy the [sample config](../../aw-gateway.modal.sample.toml). Replace
   its literal absolute paths, profile, environment, App name and both
   IDs. Run `aw-gateway --config /path/to/gateway.toml config validate`.
   This checks all resource choices and statically resolvable mounts offline.
   The first online operation verifies the helper and profile.

Use one trusted host account, local state directory and stable absolute
root config path. Keep `modal/` under the Gateway state directory private
(mode `0700`). Keep the state, credential file and helper outside any
workspace, mount or archive. With `[modal]` configured, Gateway reserves
the package's `lib/aw-gateway/modal` path against guest mounts and `cp`
even before installation or when a standalone helper is selected.
Use a separate root configuration if local
containers need broad host mounts. Typed mounts are checked when they can
be resolved. The administrator controls runtime flags and must review
other access paths, including existing containers, before enabling Modal.
The overlap check also applies to access commands that reuse a running
container. Status and teardown stay available to resolve conflicts.

The host CLI has the authority to spend money, run arbitrary commands
and discard the disk. Only trusted operators and agents should have access.
SSH and the standard HTTP API cannot use Modal. The experimental
[peer build](peer-builds.md#build-on-modal) can export named profiles.
A peer client can detach while the service continues to run the foreground
command. The guest has no Gateway agent, OIDC identity injection, SSH,
interactive shell, PTY, persistent volume or snapshot.

Gateway blocks guest networking by default. To allow normal VM networking,
set `network_enabled = true` directly under `[targets.builder]` or on a
Modal target template. Set it to `false` to override an enabled template.
Gateway passes the inverse as [`Sandbox.create(block_network=...)`](https://modal.com/docs/reference/modal.Sandbox#create).
The controller still needs API access in both cases. External policies and
command wrappers can independently keep builds offline. Changing the
effective setting gives `config_changed` on an existing session. Restore
the old setting to copy files out, then stop the VM and start a fresh ID.

[Modal ignores Dockerfile USER](https://modal.com/docs/guide/existing-images#user).
Expect direct exec to run as UID 0 inside the VM. Use the same identity
for upload, build and download. [Gateway copy](../cli.md#copy-files-and-directories) creates private files and directories
with owner-only access. Before a launch drops privileges, arrange ownership
for that user, including write access to the build tree. This does not
constrain `run`. Keep workloads requiring enforced non-root execution
off this target.

## Run a build

This Bash example uses `jq`, `sha256sum` and the sample `builder`.
Save a fresh `BUILD_SESSION_ID` and the exact `--var` pairs in the
agent's task state before starting. Set `EXPECTED_SHA256` to a trusted,
independently obtained digest of the expected `out/program` artifact.

Prepare `./reviewed-inputs` with a Makefile and approved sources. Exclude
symlinks, secrets, repository metadata and caches. Only send material
approved for third-party processing, including command arguments and logs.
Treat all returned bytes as untrusted.

```bash
set -euo pipefail
export AW_GATEWAY_CONFIG=/path/to/gateway.toml
session="${BUILD_SESSION_ID:?choose a fresh ID for each build}"
selection=(builder --session-id "$session")
size=(--var cpu=8 --var memory=16384)
aw-gateway targets --json | jq '.[] | select(.target == "builder")'
aw-gateway up "${selection[@]}" "${size[@]}" --json |
  jq -e 'select(.next_action == "run") | {session_id, resources, target_vars}'
trap 'aw-gateway stop "${selection[@]}"' EXIT

aw-gateway cp --compress --session-id "$session" ./reviewed-inputs builder:/work/src
aw-gateway run "${selection[@]}" --cwd /work/src -- make -j8
aw-gateway launch compile --session-id "$session" --var goal=test
aw-gateway status "${selection[@]}" --json

# Verify an independently obtained checksum before using the artifact.
output="$(mktemp -d)"
aw-gateway cp --session-id "$session" builder:/work/src/out/program "$output/program"
printf '%s  %s\n' "$EXPECTED_SHA256" "$output/program" | sha256sum -c -
aw-gateway stop "${selection[@]}"
trap - EXIT
```

The trap stops the VM when this script exits after a successful `up`.
An agent doing its own cleanup can keep it for diagnosis between commands.
The `8` in `make -j8` sets build parallelism independently of the VM size.
The optional `compile` launch has its own `goal` variable for each invocation.
The same name can appear independently in both scopes. A target choice
never supplies a launch variable, guest argument or environment value.

If provisioning is interrupted, [inspect the session](#recover-interruption)
and retry `up` with the original ID and choices. For supervised use,
`up builder --json` can generate an ID and use configured defaults.
Keep the returned `session_id`. All later commands require the same
target name, session ID, root config path, user and runtime context.
Use one command at a time per session. Separate sessions can run in
parallel. [Copy](../cli.md#copy-files-and-directories) consumes one
command slot, replaces the latest command result and uses the same
`exec_timeout` as `run`. Read the build result first. Use a fresh directory
for each new source tree. To update just one file, copy it to its exact
path. When using a custom pipe through `run`, check both ends. A program
can exit without consuming all input.

## Choose resources

Run `aw-gateway targets --json` before creating a session. Each local
Modal entry includes the active `vars` declarations, a `resource_vars` map
from fields to variable names, and `resources` in physical cores and MiB.
A bound field with `null` needs an explicit choice. A `null` limit without
a binding leaves that ceiling to Modal.

| Sample target | Default request | Explicit limits | Accepted target inputs |
| --- | --- | --- | --- |
| `builder` | 4 cores, 8192 MiB | 16 cores, 32768 MiB | `cpu`, `memory` |
| `fixed` | 8 cores, 16384 MiB | 16 cores, 32768 MiB | None |

Both targets are ephemeral. Only local `up` takes target variables. Use
the exact configured target name, one `--var name=value` per choice, and
the exact published spelling. Duplicate names, empty values and values
outside the menu fail. `up --json` and `status --json` report the active
session's numeric `resources` and selected `target_vars` including defaults.
These are the inputs to provisioning. Check `next_action` for readiness.
Both objects are `null` for missing, unreadable or retired sessions.

### Define a menu

Every Modal target needs `resources.cpu` and `resources.memory_mib`.
A field accepts a TOML number or one whole string reference such as
`"{var.cpu}"`. Only the four fields below support target variables.

| Resource | Units and bounds |
| --- | --- |
| `cpu`, `cpu_limit` | Physical cores from 0.125 to 64 in steps of 0.001 |
| `memory_mib`, `memory_limit_mib` | Integer MiB from 128 to 344064 |

Use `type = "enum"`, distinct nonempty string `values` and either a
string `default` in that list or `required = true`. Variable names use
1–64 ASCII letters, digits, underscores, dots or hyphens. Start with a
letter, digit or underscore. Quote a TOML key containing a dot. Use plain
unsigned decimal choices such as `"0.5"` or `"8"`. Leading zeroes,
trailing fractional zeroes, signs, spaces, exponents and units are
invalid. An unquoted CPU literal such as `4.0` is valid.

A variable request requires an explicit limit on that dimension. A limit
can also be a menu. Every allowed request must fit every independent limit.
Bind request and limit to the same variable for equality. Use distinct
names for CPU and memory. Validation checks every choice offline.

For example, this partial override on the sample `builder` allows two
CPU sizes, sets the CPU ceiling equal to the request, and keeps the
memory options inherited from `build-vm`.

```toml
[targets.builder.vars.cpu]
type = "enum"
values = ["2", "4"]
required = true

[targets.builder.resources]
cpu_limit = "{var.cpu}"
```

Set `kind = "modal"` on every Modal template and concrete target.
Gateway walks `use` in order, visiting dependencies first and applying
each template once per target. The concrete target wins. Resource and
provider fields override individually. A `vars.NAME` entry replaces the
entire declaration, including across root `extends`. Restate `type` and
`values` each time. An empty `vars` table changes nothing. Replacing the
last reference to a variable with a literal removes it from discovery and
accepted input, as on `fixed`.

[Modal resource requests](https://modal.com/docs/guide/sandbox-resources)
set a billing floor. Higher use can increase charges. Modal may throttle
CPU at its limit and terminate a VM that exceeds its memory limit.
Lowering a request menu alone leaves existing limits intact.
Placement and account restrictions still apply. Set a provider spending
limit separately.

## Run a live worker

A controller can open successive worker pipes on one offline VM. Each pipe
runs a new process. Files are shared between workers until termination,
when the entire disk is discarded. Modal compute can incur charges while
the controller waits for the next worker. Keep the VM lifetime and idle
timeout short.

Use the `workers` target in the [sample config](../../aw-gateway.modal.sample.toml)
after setting the image and controller details. The trusted Linux image
must have `/usr/bin/python3`, `/bin/cat` and a writable `/work`. Gateway
runs a small supervisor with Python's standard library. The image's
execution user runs the worker. Use an image suitable for that identity.

Use `config validate` and `targets --json` first. The controller starts
`aw-gateway owner workers --session-id ID` with a fresh ID and piped
stdin and stdout. This uses the target's resource defaults. The
[owner protocol](../owner.md#modal-worker-sessions) describes the local
socket, handback and failure handling. Send worker data over the pipe.
Arguments and static environment values are sent to the provider as
command metadata. Keep credentials out of them.

The target is unavailable to `up`, `run`, `cp`, launches and peer exports.
To transfer build inputs with `cp`, use a separate build target.
`status`, `stop`, `remove` and `reconcile` remain available. If the owner
process dies, run `reconcile` under the same account, config path and
context. Recovery terminates the VM and never replays the worker.
Check for `status = "terminated"` with `cleanup_pending = false`. Until
confirmed, the VM can keep billing and counts against the quota. Drain
all owners before rolling back. Older versions reject active records
that contain the owner identity.

## Set clocks and capacity

The root `[modal]` block selects one controller. A target declares
`kind = "modal"`, `mode = "ephemeral"`, `image` and `max_lifetime`.
Its `[targets.NAME.modal]` table requires every setting below, either
directly or through a Modal template. Use positive whole-second durations,
for example `30m` or `4h`.

| Setting | Meaning |
| --- | --- |
| `workdir` | Absolute, normalized working directory inside the image. A command may set another absolute guest `--cwd`. |
| `max_sandboxes` | Positive concurrent reservation limit per controller and target across contexts, including unresolved creates and pending cleanup. |
| `idle_timeout` | Modal terminates an idle VM after this interval. Active execution counts as activity. Status is no keepalive. |
| `exec_timeout` | Local budget per command, at least 10 seconds. Includes dispatch and completion of stream delivery. |

Each target has a separate quota for the controller user, state directory
and selected absolute root config path. Selecting a base config and its
extending config separately creates two pools. Reusing an ID across pools
can provision another billable VM. To share one quota, keep one target
and one root and vary the resource inputs.

`max_lifetime` sets Modal's absolute
[instance timeout](https://modal.com/docs/guide/sandbox-lifecycle)
between one minute and 24 hours. Both other timeouts must be shorter.
Startup has at most five minutes. Gateway conservatively budgets from
the original reservation. From remaining whole seconds it reserves 30
for cleanup and five for stream completion. It caps the command budget
at the remainder and refuses commands with less than one second left.
The worker timeout includes the extra five seconds. Reusing a VM never
extends its lifetime.

Select Modal targets by exact name. They cannot be defaults or inherit
container templates, mounts, hooks or services. Declare the target in
each concrete launch. Only explicit launch templates and that declaration
contribute options. Global launch defaults are excluded. Supply explicit
argv, typed variables, optional arguments, working directory and
environment. Host environment forwarding and reserved `AW_` and `MODAL_`
names are disabled.

## Recover interruption

`status builder --session-id ID --json` reports the provider `status`
separately from the durable `phase`. An active command can occupy a
provider-ready VM. Use `next_action` to drive automation.

| Next action | What to do |
| --- | --- |
| `run` | Check the last result and delivery, then issue the next command. A new VM still needs its sources. |
| `wait` | Back off and poll. `command_deadline_utc` is an estimate. Use `stop` to abandon the build. |
| `up` | Resume startup with the same ID and original resource choices. |
| `reconcile` | Check `reconcile builder --dry-run --json`, then run without `--dry-run` and inspect decisions. |
| `stop` | Resolve uncertain execution by discarding the VM. |
| `new_session` | Use a new ID and transfer inputs again. |
| `inspect` | Pause automation and check controller identity, configuration, provider access and local state. |

Before Gateway authorizes creation, a retry may need a fresh reservation.
It checks the current menus and defaults, including any required inputs.
Once creation is authorized, the saved selection is immutable. A retry
can omit variables or assert any subset of the original selections.
Changing a default or removing a choice from a valid config affects
future admissions. Existing VMs keep their requested size and limits.
To change size, start a new session and upload the sources again.

| Reason | Recovery |
| --- | --- |
| `invalid_target_variable` | Check `targets --json` for a missing required name, unknown key or disallowed value. |
| `resource_conflict` | Inspect `status` and repeat the saved selection or omit the conflicting assertion. |
| `resource_invalid` | Pause creation and check the reported dimension and controller bundle. |
| `config_changed` | Restore the earlier non-resource settings or stop the affected session. |
| `helper_missing` | Restore the complete Modal package or set the standalone helper path. |
| `helper_untrusted` | Check ownership and permissions on the installation and its parent directories. |
| `state_version` or `helper_version` | Restore the matching bundle and follow the switch procedure below. |

Record `command_operation_id` before a command. After an ambiguous failure
compare it with the latest ID. A changed ID with `delivery = "complete"`
and a verified `command_exit_code` identifies the guest result. Missing
JSON, missing exit status or incomplete delivery cannot prove success.
An explicit rejection before dispatch leaves the workspace available
with `delivery = "rejected"` and no exit code. A rejected create releases
the slot and retires that session ID. Resolve the reason for
`create_rejected` before trying a fresh ID. A timeout or conflict can be
ambiguous. Resume an interrupted create only with the original ID.
Interrupting the controller can leave a remote process running and billed.
Gateway can recheck a known process without replaying the command. Its
exit status cannot recover lost output. A missing process handle or an
unacknowledged dispatch blocks further execution until resolved or stopped.

`status --all --json` inspects tracked active sessions in the exact context.
`reconcile --all` also checks container cleanup. Without a context filter
reconciliation considers all stored contexts. It skips busy owners, may
finish interrupted startup, record exits or complete a requested stop, and
leaves healthy idle VMs running. It never provisions replacement VMs.
A failed stop can leave `cleanup_pending`. Restore access and retry. If
creation or ownership cannot be verified, keep the reservation and seek
operator confirmation in the provider console. Age and a missing name
alone never authorize replacement. Keep the local state and terminal
receipts. Stop and reconcile all sessions before changing the App,
relocating the config, removing a target or retiring the helper.

## Upgrade or roll back a preview controller

This version uses **active record version 2 and helper version 3**.
The storage directory `modal/v1` and version 1 termination receipts stay
in place. Container configurations keep TOML `schema_version = "1"`.

1. Pause clients. For each controller account and root, use the outgoing
   Gateway, helper and config to finish or stop all sessions across all
   contexts. For the version 1 preview, keep the matching maintenance
   Gateway, helper and config available until cleanup completes. Use the
   maintenance build to finish any retirement interrupted after the receipt
   was saved.
2. Preview `aw-gateway reconcile builder --dry-run --json` and apply with
   `aw-gateway reconcile builder --json` for each relevant target. Omit
   context filters to cover all contexts. Resolve busy or unverified
   sessions before continuing.
3. Use `aw-gateway config paths --json` to locate `user_state_dir`.
   Verify each controller's `modal/v1/<scope>/active/` and `issued/` are
   absent or physically empty. A status listing can omit an interrupted
   retirement. Leave all receipts and locks in place. Never remove state
   by hand or change roots to bypass unfinished cleanup.
4. Move preview `cpu` and `memory_mib` from `[targets.NAME.modal]` into
   `[targets.NAME.resources]`. The old locations are rejected. Keep
   numeric requests and omit both limits to retain provider defaults.
   Switch the binary, helper and config together. Run `config validate`
   and inspect `targets --json` before resuming clients. For rollback,
   drain with the outgoing matched pair, remove any `network_enabled`
   keys and restore the complete prior bundle. Earlier Modal controllers
   always block guest networking.

An incompatible active record blocks new admissions. `status --all --json`
and Modal reconciliation return a `modal_inventory_error` entry with
`reason = "state_version"` and exit nonzero. Treat this as incomplete
inventory. Compatible sessions can still be inspected and stopped by ID.

## Controller network and qualification

Allow TLS with HTTP/2 streaming gRPC and trailers to `api.modal.com:443`,
`api.modal2.com:443` and the worker command routers returned for approved
placements (for example `task-*.w.modal.host:443`). Inspected traffic uses
POST under `/modal.client.ModalClient/` and
`/modal.task_command_router.TaskCommandRouter/`. Allow long-running
streams and size limits for expected artifacts. Avoid logging payloads or
authorization metadata. Set `modal.proxy_url` for an explicit HTTP CONNECT
proxy without credentials and `modal.ca_file` for an additional trusted PEM
bundle. The helper ignores ambient proxy settings. It never switches to
direct access after a configured proxy fails.

To qualify a controller, run the [synthetic smoke test](../../scripts/test-modal-live.py)
against a dedicated target with enough time and scratch space. This
requires GNU tar in the guest. It provisions billable compute, uploads incompressible data, compiles and
runs a Python build, checks a known guest failure, verifies the returned
artifact by SHA-256 and confirms termination. Use `--payload-mib 512` for
a larger transfer. Supply `--var NAME=VALUE` for each required choice.
The test checks those selections on the live session. Allow enough idle time to finish receiving buffered
output after a guest process exits. The test prints command times separately.

```sh
python3.12 -I -B scripts/test-modal-live.py \
  --binary target/release/aw-gateway --config /path/to/gateway.toml \
  --target builder --payload-mib 8
```
