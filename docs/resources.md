# Guest networking and resources

[AW Gateway](../README.md) · [Documentation](README.md)

Set [guest networking](#guest-networking) and [container resource limits](#container-resource-limits)
in the [target configuration](configuration.md#targets-and-runtimes).
For VM sizes, see [Modal resource menus](guides/modal.md#choose-resources).

## Guest networking

Set `network_enabled` directly on a target or its template. To run
commands and copy files without an external guest network, start with
the [Podman runtime-exec example](../examples/podman/gateway-runtime-exec.toml).
Add the following line to `[targets.ubuntu]`. Keep its existing
`[targets.ubuntu.access]` table with `method = "runtime_exec"`.

```toml
network_enabled = false
```

| Setting | [Modal](guides/modal.md) | Podman, Docker, Colima and Apple Container |
| --- | --- | --- |
| Omitted | Blocked | Keep the engine settings and any raw network flags |
| `false` | Blocked | Create with `--network none` |
| `true` | Normal VM networking | Use the engine default, which can include the host network |

A later explicit boolean overrides an earlier one. Each template applies
once for this field, including shared dependencies. Container
`target_defaults` cannot affect Modal. There is no unset value. Keep the
switch in selected templates if other containers need a custom network.

With either boolean, omit raw network selectors such as `--network`, `--net`
and Podman pod options from `runtime.extra_run_args`. Gateway also reserves
the `io.aw-gateway.network-enabled` label and rejects `--label-file` and
`--`. With `false`, remove port publishing, network aliases, links, address
and DNS options, published-port SSH and `tls_tcp` relay routes. Socket SSH
can still bridge to a guest loopback listener on supported engines. Apple
Container needs `runtime_exec` for offline use.

External policy and command wrappers can still restrict an enabled guest.
Disabling networking leaves host image pulls and control connections alone.
Check host mounts, Unix sockets, proxies and hooks separately. They can
provide indirect access. Review services that need network access at startup.

Gateway checks the creation label and native configuration before reusing
or restarting a managed container and after starting one. This requires
the engine to report its network mode or, on Apple, configured attachments.
The entrypoint can run before verification. Gateway does not monitor later
changes. Restart long-running Gateway processes after config edits.

**Changing settings** requires a fresh instance if the recorded setting
differs or an existing container has no label. Save files first. Restore
the prior configuration if needed for `cp`. Inspect with `status`, then
`remove` and recreate or choose a fresh session ID. A stopped container
keeps its setting. Omitting the field again leaves existing containers
unchanged. For rollback to an older Gateway, remove the key and preserve
offline container creation with `runtime.extra_run_args = ["--network", "none"]`
alongside any other required flags. Follow the
[Modal rollback procedure](guides/modal.md#upgrade-or-roll-back-a-preview-controller)
for VMs.

## Container resource limits

This example gives a Podman container 4096 MiB of memory and a choice
of CPU limits. [Build the Ubuntu image](guides/podman.md#build-the-image),
[check engine support](#check-engine-support) and put `aw-gateway` on
`PATH`. From the checkout root, save the following as `build.toml`.
It inherits the runtime-exec example and changes `ubuntu` to an
ephemeral target with a separate workspace for each session ID.

```toml
extends = "examples/podman/gateway-runtime-exec.toml"

[targets.ubuntu]
mode = "ephemeral"
ephemeral_name = "build-{session_id}"
network_enabled = false
stop_when_idle = true
remove_on_stop = false

[targets.ubuntu.workspace]
path = "workspaces/build-{session_id}"
cleanup = "never"

[targets.ubuntu.resources]
cpu_limit = "{var.cores}"
memory_limit_mib = 4096

[targets.ubuntu.vars.cores]
type = "enum"
values = ["2", "4", "8"]
default = "4"
```

Use a fresh session ID and choose a CPU limit that the engine supports.
The example selects eight cores, uploads an existing file and prints its
checksum on the host and in the guest. The image includes the Python 3.9+
interpreter that `cp` needs in the guest.

```bash
(
  set -e
  export AW_GATEWAY_CONFIG="$PWD/build.toml"
  aw-gateway config validate
  aw-gateway targets --json
  aw-gateway up ubuntu --session-id job7 --var cores=8 --json
  sha256sum examples/podman/Containerfile.ubuntu
  aw-gateway cp --session-id job7 examples/podman/Containerfile.ubuntu ubuntu:/tmp/Containerfile
  aw-gateway run ubuntu --session-id job7 -- sha256sum /tmp/Containerfile
  aw-gateway status ubuntu --session-id job7 --json
)
```

The checksums should match. When finished, save any needed files and
run `aw-gateway --config ./build.toml remove ubuntu --session-id job7`.
This removes the container and its uploaded file. The host workspace
`~/workspaces/build-job7` remains.

For a fixed target, add only the `resources` and `vars.cores` tables
under that target and omit `--session-id` on every command. To fix the
CPU limit at four cores, use `cpu_limit = 4` and omit the `vars.cores`
table and `--var`.

Only local `up --var` accepts target choices. Name the exact configured
target even if it is your default. Image aliases cannot select resources.
Pass each variable once, using the exact spelling from `targets --json`.
Repeat the same choices and session ID on retries. `run`, `launch`, `cp`,
`connect`, `shell`, SSH and HTTP use defaults when creating a container.
For a required choice, first run local `up --var`. Launch variables are
independent. Target variables cannot appear in commands, paths, names or
runtime arguments.

**The selection belongs to the container.** Reuse and restart keep the
original limits, even if a default changes. An omitted variable accepts
the recorded value, including a required choice. A supplied value must
match. Gateway never resizes a container. To change size, use another
ephemeral ID or [save your files and recreate](#check-limits-and-recover-files).

Removal ends the selection. Even with the same ID, a later automatic
start uses defaults. Keep the container and workspace for a multi-step
build. `up` alone does not hold a runtime-exec session open. Without
another active session, `cp` rejects uploads that idle cleanup could
discard. A download can also trigger cleanup. Review
[copy and cleanup behavior](cli.md#session-and-failure-behavior).
For disposable containers, replace `default` with `required = true` to
prevent automatic fallback and run `up --var` before each command that
needs a new instance.

### Define limits and choices

| Field | Podman, Docker and Colima | Apple Container |
| --- | --- | --- |
| `cpu_limit` | 0.125 to 64 cores in steps of 0.001 | 1 to 64 whole virtual CPUs |
| `memory_limit_mib` (whole MiB) | 128 to 344064 | 200 to 344064 |

Omit either field to leave it to the engine. An empty `resources` table
is invalid. Only Modal accepts the request fields `cpu` and `memory_mib`.
Each limit accepts a number or one complete `"{var.NAME}"` reference.
Use a separate enum for each dimension. Give it distinct decimal strings
such as `"0.5"` or `"4"` and either a listed string `default` or
`required = true`. Omit units, signs, leading zeroes and trailing
fractional zeroes. `config validate` checks every choice offline.
Variable names use 1–64 ASCII letters, digits, underscores, dots or hyphens.
Start with a letter, digit or underscore and quote TOML keys containing dots.

Container targets, templates and `target_defaults` can each define limits
and variables. Limits merge field by field. A new `vars.NAME` replaces
the whole declaration. Gateway applies each template once for these two
tables, including shared dependencies. Only variables referenced by an
effective limit are selectable. A target cannot unset an inherited limit.
Keep limits in a template if only some targets need them.

### Check engine support

Test with the actual engine, user and daemon or VM profile for the target.
Run `up` for a fresh instance and inspect its settings with the engine.
On Linux, CPU quotas bound aggregate CPU time without pinning CPUs or
reserving capacity. The memory limit leaves swap policy separate.
An outer VM or cgroup can further reduce available capacity.

| Runtime | Engine settings | What to check |
| --- | --- | --- |
| [Docker](https://docs.docker.com/engine/containers/resource_constraints/) and [Colima](https://github.com/abiosoft/colima#docker) | `--cpus`, `--memory` | Check `docker info --format '{{json .}}'` for an active `CgroupDriver`. CPU requires `CpuCfsPeriod` and `CpuCfsQuota`. Memory requires `MemoryLimit`. |
| [Podman](https://docs.podman.io/en/latest/markdown/podman-run.1.html) | `--cpu-period 100000`, `--cpu-quota`, `--memory` | `podman info --format json` must show an active cgroup manager. Rootless Podman needs cgroup v2. On v2 the requested controllers must be available. |
| [Apple Container](https://github.com/apple/container/blob/main/docs/command-reference.md) | `--cpus`, `--memory` | The engine checks host limits for virtual CPUs and guest RAM. |

**Rootless Podman needs delegation.** The account running Podman needs
permission to create a child cgroup and apply the requested controllers.
A controller listed by `podman info` can still be unavailable to that
account. See [checking Podman limits](guides/podman.md#check-resource-limits).

For configured limits, Gateway checks Linux engine capabilities before
creation or restart. It accepts the `systemd` and `cgroupfs` drivers or
managers. On all engines it verifies the configured limits on reuse,
before restart and after startup. An inconclusive check blocks readiness.
The engine may already have run the entrypoint by the time Gateway inspects
the new instance. These checks verify configuration and cannot guarantee
scheduler behavior or guard against later administrator changes.

For a running Podman container with limits, inspect must identify the
cgroup manager as `systemd` or `cgroupfs`. With `cgroupfs`, Gateway also
checks that `State.CgroupPath` names the container by its full ID. This
catches containers left in the caller's cgroup even when inspect reports
the requested numbers. A failed check blocks new work, including copies,
and targeted status reports `limit_mismatch`. Stopped containers may omit
the path. Gateway checks it again after restart.

Without structured limits, Gateway leaves the engine command and
`runtime.extra_run_args` unchanged and makes no extra capability probes.
With either limit, you can still pass unrelated options such as
`--cap-add` and `--cgroupns` where the engine supports them.
Gateway rejects conflicting arguments for **both** dimensions, including
`--memory-swap` even on a CPU-only target. This also covers `--cpus`,
`--cpu-*`, `--cpuset-*`, `--nano-cpus`, `--memory`, `--memory-*`,
`--kernel-memory`, `--oom-kill-disable`, `-m`, `-c`, `--cgroups`,
`--cgroup-conf`, `--cgroup-parent`, `--label-file`, `--` and assignments
to the reserved `io.aw-gateway.resources` label. Checks include attached
values, short option clusters and rendered arguments.

### Check limits and recover files

Use the local CLI to inspect configured and recorded limits. SSH and
HTTP do not expose the container resource selection fields. Targets
with no configured or recorded limits omit the resource fields.

- `targets --json` shows active `vars`, their field-to-name mapping in
  `resource_vars` and numeric defaults in `resources`. For `ubuntu`,
  `resource_vars.cpu_limit` is `"cores"` and `resources.cpu_limit` is `4`.
  A `null` limit with a binding needs an explicit choice. Without a binding
  it uses the engine default.
- `up --json`, `status --json` and `status --all --json` show the recorded
  `resources` in cores and MiB and selected strings in `target_vars`,
  including defaults. For `job7`, `resources.cpu_limit` is `8` and
  `target_vars.cores` is `"8"`. These describe the creation settings.
  To check actual usage, consult the engine. Without a valid record both
  fields are omitted.
- Targeted `status --json` reports the first applicable `resource_error`
  below without changing lifecycle status or exit code. An absent container
  has no resource error. `status --all` reads labels only and can report
  just the first two errors.

| `resource_error` | Meaning |
| --- | --- |
| `invalid_record` | The resource label is malformed. |
| `missing_record` | Limits are configured but the existing container has no resource label. |
| `limit_mismatch` | The engine settings differ from the record or cannot be verified. |
| `policy_changed` | A fixed limit, binding or allowed choice no longer permits the recorded selection. |

With limits configured, Gateway refuses reuse on disagreement and leaves
a running instance alone. A failed start can leave a stopped container
that requires explicit removal. `status`, `stop`, `remove` and `reconcile`
remain available.

**Save needed files before removal.** Removal can discard the container's
files and trigger workspace cleanup. After a policy change, restore the
previous settings, review [copy and cleanup behavior](cli.md#session-and-failure-behavior)
and copy files out with `cp`. Then remove and recreate the container.
An existing container without a record also requires recreation to apply
limits. Removing all structured limits disables these admission checks
and leaves the engine settings and recorded limits in place until removal.
