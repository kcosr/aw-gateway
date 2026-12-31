# Container agent services

[AW Gateway](../README.md) · [Documentation](README.md)

## Enable the agent

Gateway renders the effective `container_agent` settings into the
container state directory when the target enables the agent. It runs
`aw-container-agent` directly unless `container_bootstrap.enabled` is
also true. In that case `aw-container-bootstrap` prepares the user, group,
home and state, runs the [bootstrap steps](lifecycle.md#startup-and-shutdown-steps)
and replaces itself with the agent. The runtime supplies an init process.

An agent-free [runtime-exec target](ssh.md#local-workstation-mode) can
run commands and manage container lifecycle without supervised services.
For standalone operation, see the [agent sample](../container-agent.sample.toml)
and [CLI reference](cli.md).

The container agent supervises configured services, exposes the SSH bridge, and
answers gateway control requests over a private Unix-domain control socket.
Disabling the control socket is useful for published-port SSH backends, but it
also removes agent-control readiness and mutating control requests through that
socket. Mutating control requests require `AW_CONTAINER_CONTROL_TOKEN`; if the
control socket is enabled without that token, status remains available but
shutdown, reap, and session-hold requests fail as unauthorized.
Gateway-managed control and SSH bridge sockets live under target control socket
config, not under durable workspace state. Before starting a container, the gateway
checks the resolved host and in-container Unix socket paths and fails fast if
any path exceeds the platform socket path limit.

## Define a service

This example uses the SSH helper from the [Linux deployment](guides/podman.md).
Install or mount the command at the given path first.

```toml
[[target_defaults.container_agent.services]]
name = "container-sshd"
required = true
user = "root"
command = ["/opt/aw-gateway/bin/start-container-sshd"]
restart = "always"
depends_on = []

[target_defaults.container_agent.services.health_check]
type = "tcp"
host = "127.0.0.1"
port = 22
interval = "2s"
timeout = "1s"
```

A service needs a unique `name` and a nonempty `command` argument list.
Set `cwd` for a working directory and `env` for the [service environment](#service-environment).

| Setting | Default | Meaning |
| --- | --- | --- |
| `user` | `root` | Account inside the guest. Set an explicit user when the service needs fewer privileges. |
| `required` | `true` | Include this service in agent readiness. |
| `depends_on` | `[]` | Wait for prerequisites before starting. The [relay](access-flow.md#service-dependencies) uses the reserved name `@access-flow-relay`. |
| `restart` | `always` | Other policies are `on_failure` and `never`. |
| `restart_backoff`, `restart_backoff_max` | `2s`, `30s` | Initial and maximum restart delays. |
| `startup_timeout` | `10s` | Health grace period after starting the process. Time waiting for dependencies is separate. |
| `shutdown_timeout` | `10s` | Grace after SIGTERM before forcing the child to stop. |
| `preserve_core_limit` | `false` | Keep the inherited hard [core limit](#core-limits-for-development) for the service and its children. Gateway configuration only. |

Use process, TCP or HTTP health checks. HTTP checks can require status
codes and top-level JSON field matches.

Define dependent services together. Each defaults, template or target
layer checks its own service names and dependencies. A later service of
the same name replaces the **whole service** in target composition.
[Root `extends`](configuration.md#root-config-extends) merges service
entries by name before that validation.

Service processes default `HOME` to the configured user's passwd home and
`USER` and `LOGNAME` to that account's name, resolved inside the container.
Explicit service `env` entries override these defaults. These environment
values do not change the process user, its configured working directory, or
the marker location described below.

## Core limits for development

By default the Linux agent sets both soft and hard `RLIMIT_CORE` to zero
for all supervised services. To let developers raise the soft limit up to
the runtime's hard limit, choose either or both settings on a trusted
development target. This example assumes the SSH service above and a
worker installed in the image.

```toml
[targets.dev]
preserve_ssh_core_limit = true

[[targets.dev.container_agent.services]]
name = "worker"
user = "{container_user}"
command = ["/usr/local/bin/worker"]
preserve_core_limit = true
```

- The SSH setting covers the entire `container-sshd` tree, including the
  daemon, interactive sessions, commands and transfers. Use only the target
  setting for that name. It has no effect without an SSH endpoint.
- A worker started by the agent needs its own setting, even on an SSH
  target. Selection includes currently disabled services and survives
  restarts. A service that inherits the [deployment identity](access-flow.md#identity-tokens)
  cannot opt in. Review other secrets the process can access.
- Selected services start with soft zero. Bootstrap steps and other
  services always start with both limits zero. Direct `aw-gateway run`,
  `shell` and launch commands keep both limits supplied by the engine.

Check the actual limits separately in each process tree. Login scripts,
PAM and applications can change them. With a positive hard limit, the
second command below enables core files for just one program in Bash.

```bash
grep 'Max core file size' /proc/self/limits
(ulimit -S -c hard && exec ./my-app)
```

A zero hard limit stays zero and the agent logs a warning if asked to
preserve it. For Docker or Podman you can request a ceiling at creation.
This example requests 1 GiB for the container, including direct execs.
Keep any other required arguments in the same array. Rootless runtimes
may reject a value above the caller's hard limit.

```toml
[targets.dev.runtime]
extra_run_args = ["--ulimit", "core=0:1073741824"]
```

**Save your work before changing the selection.** Follow the
[recreation steps](deployment.md#changing-core-limits) for an existing
container. The settings grant permission to adjust a limit. Actual
[core files](https://man7.org/linux/man-pages/man5/core.5.html) also
depend on the kernel's `core_pattern` and a writable destination. A piped
collector can ignore `RLIMIT_CORE`. Keep dumps private, limit disk usage
and plan for deletion. Gateway leaves storage and kernel settings alone.

## User-controlled optional services

An administrator can let the configured service user enable or disable a service
with an empty file in that user's home:

```toml
[[target_defaults.container_agent.services]]
name = "background-worker"
user = "{container_user}"
required = false
command = ["/usr/local/bin/background-worker"]
restart = "always"

[target_defaults.container_agent.services.enablement]
kind = "user_marker"
```

In standalone agent configuration, use `container_agent.services` instead of
`target_defaults.container_agent.services`. Omitting `enablement` retains
unconditional supervision. Marker-controlled services must set `required = false`;
they cannot be prerequisites in another service's `depends_on` or the relay's
`start_after_services`. They can depend on unconditional services and
`@access-flow-relay`. Disabling a service does not stop its dependencies.

The marker is always
`<service user's passwd home>/.config/aw-container-agent/services/<name>.enabled`.
The path does not use the agent's `HOME`, the CLI's `HOME`, or XDG environment
overrides. The marker must be a regular file owned by that service UID. Symlinks
in the marker directory path or at the marker itself are rejected. Contents are
ignored: a marker cannot provide or modify the administrator-declared command.

At startup the agent publishes a non-secret catalog of toggleable service names
and configured users to `/run/aw-container-agent/services.json`. The catalog is
owned by the agent UID and readable by users; its directory must be controlled by
the agent administrator, with no group/other write permission. It is separate
from private agent configuration, tokens, and runtime state. The agent atomically
replaces it at startup, including retiring entries removed from configuration.
Unconditional-only agents do not create a catalog unless explicitly configured
or replacing an existing default catalog.

Administrators can set `container_agent.service_catalog` (or the corresponding
Gateway target setting) to another absolute file path. Ensure users can traverse
its parent directories, and pass the same path as `service --catalog PATH`.
An agent running without permission to create the default `/run` directory needs
an administrator-prepared directory or an alternate catalog path. Changing the
catalog location does not change the home-relative marker convention.

Run these commands inside the container. If the agent is mounted outside
`PATH`, use its absolute path, such as `/opt/aw-gateway/bin/aw-container-agent`.

```sh
aw-container-agent service list
aw-container-agent service status background-worker
aw-container-agent service enable background-worker
aw-container-agent service disable background-worker
```

These commands read the catalog and inspect, create, or remove markers with the
caller's ordinary filesystem permissions. They do not read private agent
configuration, require a control token, contact a socket, or start/stop processes.
Only services assigned to the caller's UID are available. `list` and `status`
report saved preferences, **not live process health**. Repeated enable/disable
operations are harmless. The CLI rejects unknown service names and invalid
marker objects; removing a service from the catalog leaves any old marker inert.

The supervisor checks immediately at startup and before spawning, and polls
every 30 seconds while disabled, waiting for dependencies, backing off, or running.
Enablement takes effect within approximately one polling interval; dependencies
can delay process startup further. Disablement begins graceful SIGTERM shutdown
within approximately one interval, honors `shutdown_timeout`, then uses SIGKILL
if needed. Agent shutdown also waits for any disable-triggered stop already in
progress. A marker recreated during stopping does not create a second process
until the old child has stopped.

While enabled, normal restart policy applies. An exited `restart = "never"`
service stays exited while its marker remains present. An observed disable then
enable permits a fresh start and resets restart backoff. Changes entirely between
polls can be missed; rapid marker toggling is not a reliable restart command.
Agent status distinguishes `disabled`, `starting`, `running`, `stopping`,
`exited`, and `failed`. Invalid marker inspection is reported as a failure, not
successful disablement. These optional services do not affect overall readiness.

Markers persist only when their home directory is preserved. They neither start a
stopped container nor preserve it from idle shutdown by themselves. Existing
`preserve_processes` matching can preserve the container while a configured
process actually runs; no idle policy changes are implicit in service enablement.

## Service environment

Services do not inherit sensitive gateway environment by default. A service
receives `AW_IDENTITY_TOKEN` only when explicitly configured in the service
`env` table, such as an ACL Proxy using typed HTTP parent presentation:

```toml
[target_defaults.container_agent.services.env]
AW_IDENTITY_TOKEN = { inherit = "AW_IDENTITY_TOKEN" }
STATIC_VALUE = { value = "example" }
FROM_FILE = { file = "/run/secrets/example", required = false }
```

Set one of `value`, `inherit` or `file` per entry. Both `interpolate`
and `required` default to `true`. Template interpolation applies to literal `value`
strings and `file` paths when `interpolate = true`; values loaded from files or
inherited environment variables are passed through literally.
`AW_IDENTITY_TOKEN` inheritance is the narrow exception: it must use the exact
canonical key and source shown above. The agent consumes and removes that
source before creating runtime threads, retains it in clearing sensitive
storage, and materializes it only for each start or restart of an approved
service.
When either a relay or service requests the host identity token, target
`container_env`, `session_env`, and `session_env_inherit` cannot author or
expose `AW_IDENTITY_TOKEN`. The gateway's typed relay/service injection is the
only container boundary for that deployment token.

See [identity token retrieval](access-flow.md#credential-helper) for provider and cache rules.

## Runtime environment

The gateway and container agent coordinate through environment variables and
private state files:

Access Flow execution context is not an environment variable. The gateway
serializes its optional literal value into the private generated container-agent
configuration, and the agent compiles it into the immutable relay plan.

- `AW_IDENTITY_TOKEN`: inherited by the gateway, retrieved from its configured
  identity-token helper, or read from the private credential file. It is
  provisioned only when a bearer Access Flow relay or an explicit service
  inheritance requires it; the relay may map it to its configured agent
  variable.
- `AW_CONTAINER_CONTROL_TOKEN`: generated per container and passed only to the
  container agent for mutating control-socket requests. Mutating requests fail
  closed when this token is absent.
- `AW_AUTHENTICATED_UID` and `AW_AUTHENTICATED_GID`: authenticated host user
  identity used by the container agent for peer validation and service-user
  handling. If either variable is present, both must be present and numeric.
- `AW_CONTAINER_STATE_DIR`: in-container durable state path for generated agent
  config, logs, SSH policy snippets, and session data.
- `AW_CONTAINER_AGENT_ALLOW_PROCESS_REAP=1`: enables actual process reaping;
  without it, reaping reports remain dry-run.
- `AW_SSHD_POLICY_CONFIG`: generated SSH transfer-policy file consumed by
  container SSHD helper scripts.
- `AW_SSHD_AUTHORIZED_KEYS_FILE`: absolute in-container path to the
  gateway-managed authorized-keys file. AW Gateway injects the computed value
  into the conventional `container-sshd` service, and `start-container-sshd`
  replaces the global `AuthorizedKeysFile` directive with it.
- `AW_SSHD_SETENV_CONFIG`: generated SSHD `SetEnv` snippet for configured
  session environment variables. When set, the helper requires this file to be
  readable and merges its values with base `sshd_config_agent` `SetEnv`
  defaults into one global `SetEnv` directive; generated values win by key.

The SSHD helper also supports test/override hooks:
`AW_SSHD_BASE_CONFIG`, `AW_SSHD_RUNTIME_CONFIG`, `AW_SSHD_RUN_DIR`,
`AW_SSHD_DRY_RUN_CONFIG`, and `AW_SSH_COMMAND_FILTER`.
