# Gateway configuration

[AW Gateway](../README.md) · [Documentation](README.md)

Start with a [deployment example](deployment.md) for your runtime. This
page explains how Gateway picks a file, resolves a target and applies
defaults. See [networking and resources](resources.md) for settings fixed
at creation.

- [Choose a configuration](#choose-a-configuration) · [Settings by section](#settings-by-section)
- [Targets and runtimes](#targets-and-runtimes) · [Delegated context](#delegated-context) · [Container identity](#container-identity)
- [Workspaces and control sockets](#workspaces-and-control-sockets) · [Host socket exposures](#host-socket-exposures) · [Environment](#container-and-session-environment)
- [Templates and includes](#templates-and-includes) · [Root config extends](#root-config-extends) · [Template variables](#template-variables) · [Logging](#logging)

## Choose a configuration

The host CLI looks for a Gateway configuration in this order.

1. `--config PATH`
2. `AW_GATEWAY_CONFIG`
3. The user's `gateway.toml`, if present, under
   `{AW_GATEWAY_CONFIG_HOME|XDG_CONFIG_HOME|~/.config}/aw-gateway/`
4. `/etc/aw-gateway/gateway.toml`, if present

An explicit flag or environment path wins even if the file is missing.
Use `aw-gateway config paths` or `aw-gateway config paths --json` to
inspect the candidates, selection and user directories.
The user state directory is
`{AW_GATEWAY_STATE_HOME|XDG_STATE_HOME|~/.local/state}/aw-gateway/`.
The [workspace](#workspaces-and-control-sockets) holds separate per-container
state.

Inside the container, `aw-container-agent` looks for `--config`, then
`AW_CONTAINER_AGENT_CONFIG`, then `/etc/aw-gateway/container-agent.toml`.
`aw-container-bootstrap` uses that same lookup for logging. It reads
its own file from `--bootstrap-config`, `AW_CONTAINER_BOOTSTRAP_CONFIG`
or `/etc/aw-gateway/container-bootstrap.toml` and starts the agent with
the file's `agent_config` path. Gateway passes explicit paths for the
files it generates.

### Validate the files

Gateway and the standalone agent require `schema_version = "1"` at the
top of the root TOML file. Gateway can inherit it via
[`extends`](#root-config-extends). From the checkout with the binaries on
`PATH`, check the [Gateway sample](../aw-gateway.sample.toml) and
[agent sample](../container-agent.sample.toml).

```bash
aw-gateway --config aw-gateway.sample.toml config validate
aw-container-agent --config container-agent.sample.toml config validate
```

Both commands print `ok` and exit 0 on success. Errors produce a
diagnostic and a nonzero exit code. Validation runs offline but opens
configured [log files](#logging). Replace example paths with writable
locations first. Validation cannot confirm that an image, socket,
service or credential is available.

The Gateway sample illustrates the syntax with a placeholder image.
Use `aw-container-agent config init ./container-agent.toml` to create
a standalone agent starter file.

## Settings by section

A root configuration needs at least one target. For container configurations,
set `default_target` to a container target name or define `[targets.default]`.
The CLI uses an explicit selection first, then the user's saved selection
(`set-default`), then the configured default. Modal targets always require
explicit selection, either by name or through a named launch.

| Setting | Purpose |
| --- | --- |
| `[runtime]`, `[targets.NAME]` | [Container engine, image and naming](#targets-and-runtimes). |
| `[modal]`, `[targets.NAME.modal]` | [Modal controller and VM settings](guides/modal.md). |
| `[target_defaults]`, `[target_templates.NAME]`, `use` | [Shared container settings and reusable templates](#templates-and-includes). |
| `includes`, `extends` | [Split definitions into files or inherit a base](#config-composition-order). |
| `[context_vars.NAME]` | [Non-secret runtime metadata](#delegated-context). |
| `[launch_defaults]`, `[launch_templates.NAME]`, `[launches.NAME]` | [Named commands, variables and setup steps](launches.md). |
| `[ssh_dispatch]`, `[client_config]` | [Host SSH actions and generated client aliases](ssh.md). |
| `[http]`, `[http.auth]` | [Optional HTTP listener, actions and authentication](http-api.md). |
| `[identity_token]` | [Credential helper](access-flow.md#credential-helper) for new containers. |
| `[logging]` | [Destinations, levels and rotation](#logging). |

Target, template, launch, launch variable, service and runtime profile names
start with an ASCII letter, digit or underscore. They can also contain dots
and hyphens after the first character. Quote TOML keys containing dots.
The launch name `show` is reserved.

These settings go under a container target, container target template or
`target_defaults`. For example, use `[targets.ubuntu.identity]` to set the
identity of the `ubuntu` target.

| Setting | Purpose |
| --- | --- |
| `access.method`, `local_ssh` | [SSH access or direct runtime execution](ssh.md). |
| `owner_profiles` | [Exclusive owner sessions](owner.md) with independent worker pipes and PTYs on Linux with Podman or [native Docker](guides/docker.md#prepare-an-owner-target). |
| `owner_pty_slots` | Maximum concurrent terminals per [owner session](owner.md). Accepts 0 through 64. Defaults to 4 with a PTY profile. |
| `identity`, `container_user`, `container_home` | [Bootstrap and session identity](#container-identity). |
| `workspace`, `container_mounts`, `control_sockets`, `host_socket_exposures` | [Host paths and socket access](#workspaces-and-control-sockets). |
| `network_enabled`, `resources`, `vars` | [Guest networking and CPU and memory limits](resources.md). |
| `runtime.extra_run_args`, `container_env`, `session_env`, `session_env_inherit` | [Runtime options and environment](#container-and-session-environment). |
| `lifecycle_steps`, `host_steps`, `container_bootstrap`, `container_bootstrap_steps` | [Host hooks and in-container preparation](lifecycle.md#startup-and-shutdown-steps). |
| `stop_when_idle`, `remove_on_stop`, `idle_cleanup`, `workspace.cleanup` | [Session exit and cleanup](lifecycle.md). |
| `container_agent`, `container_agent.services`, `container_agent.service_catalog`, `container_agent.ssh_bridge` | [Service supervision, dependency checks and SSH bridge](services.md). |
| `container_agent.access_flow_relay`, `container_agent.access_flow_execution_context` | [Access Flow routes and optional shared label](access-flow.md). |
| `container_ssh.transfer` | [SFTP and legacy SCP policy](ssh.md#transfer-policy-and-dispatch-permissions). |

## Targets and runtimes

Omitting `kind` selects a container. All container targets share one
`[runtime]` table. Set `program` to an executable path to override the
default program found on `PATH`.

| `runtime.type` | Program | Runtime-specific settings |
| --- | --- | --- |
| [`podman`](guides/podman.md) (default) | `podman` | Use a local Linux installation for the supplied examples. |
| [`docker`](guides/docker.md) | `docker` | Only Docker accepts `docker_host`, for example `"unix:///var/run/docker.sock"`. |
| [`colima`](guides/colima.md) | `docker` | Only Colima accepts `profile` (default `"default"`). Gateway sets `DOCKER_HOST` to `unix://{home}/.colima/<profile>/docker.sock`. |
| [`apple_container`](guides/apple-container.md) | `container` | Experimental. Requires Apple silicon, macOS 26+ and Apple Container 1.0.0+ (1.1.0+ for host socket exposures). |

For Apple Container, Gateway checks `container system version --format json`
and `container system status --format json` before runtime operations.
Run `container system start` if stopped. Disable the agent control socket.
For SSH, set `local_ssh.backend = "published_port"` and
`local_ssh.readiness = "ssh_only"`. For local command execution without
SSH, use `access.method = "runtime_exec"`.

### Container defaults

This excerpt from the [Podman runtime-exec example](../examples/podman/gateway-runtime-exec.toml)
shows how to select the image and keep one named container. The complete
file also configures the session user, workspace and access method.

```toml
[runtime]
type = "podman"

[targets.ubuntu]
image = "aw-gateway/ubuntu-base"
mode = "fixed"
name = "{image_slug}"
stop_when_idle = false
remove_on_stop = false
```

Use a real image reference with slash-separated repository components and
an optional `:tag` or `@digest`. Avoid whitespace, control characters and
a leading `-`. The [Podman guide](guides/podman.md) shows how to build
the example image.

- `mode = "fixed"` is the default and requires `name`. Choose a unique
  name for each container in the engine. `{image_slug}` alone can collide
  when multiple targets share an image.
- `mode = "ephemeral"` requires `ephemeral_name` and `stop_when_idle = true`.
  Include `{session_id}` in the name so each session gets its own container.
  Set `remove_on_stop` and [workspace cleanup](lifecycle.md#workspace-cleanup-and-cancellation)
  separately. Both stop and removal flags default to `false`.
- `access.method` defaults to `"ssh"`. Configure an SSH endpoint for
  interactive SSH. With `access.method = "runtime_exec"`, Gateway disables
  managed SSH and uses the engine's exec operation for shells and commands.
  See the [Podman example](guides/podman.md#run-without-ssh). Adding
  [`owner_profiles`](owner.md) reserves the target for the local `owner`
  command. The agent then starts processes from those profiles and
  ordinary command and shell access is disabled.
- `container_agent.enabled` defaults to `true` and
  `container_bootstrap.enabled` to `false`. Without bootstrap, an
  agent-enabled image needs `aw-container-agent` on its path. With bootstrap,
  `entrypoint` and `agent_program` default to `aw-container-bootstrap`
  and `aw-container-agent` under `/opt/aw-gateway/bin/` in the container.
  With the agent disabled, Gateway runs `sleep infinity`.
- `preserve_ssh_core_limit` defaults to `false`. With an SSH endpoint it
  requires an agent service named `container-sshd`. Set `preserve_core_limit`
  independently on other services. See [core limits for development](services.md#core-limits-for-development)
  for Linux guests, including those managed from macOS. Both settings
  apply only to container targets.
- Use [guest networking](resources.md#guest-networking) to choose network
  access at creation and [container resource limits](resources.md#container-resource-limits)
  for optional CPU and memory ceilings. Omitting these settings keeps the
  engine defaults and raw runtime flags.

### Modal targets

Each [Modal target and template](../aw-gateway.modal.sample.toml) declares
`kind = "modal"`. Each template works only with targets of the same kind.
Modal targets skip container defaults. Set requests with `resources.cpu`
and `resources.memory_mib`. Variable requests need explicit ceilings
(`cpu_limit` or `memory_limit_mib`). See [resource menus and units](guides/modal.md#choose-resources)
and the [preview controller switch procedure](guides/modal.md#upgrade-or-roll-back-a-preview-controller).

Adding `owner_profiles` reserves a Modal target for the local
[`owner` command](guides/modal.md#run-a-live-worker). Set a default for
each resource variable and keep networking disabled. Profiles must use
`required = true`, `pty = false` and an absolute working directory at or
below `modal.workdir`. Only zero is valid for `owner_pty_slots`.

## Delegated context

Trusted callers can partition runtime identity with declared keys. Every
fixed target's `name` must reference every required key. If callers need
separate files, also give them separate workspace paths. For example, save
this file as `context.toml` beside the repository's `examples/` directory.

```toml
extends = "examples/podman/gateway-runtime-exec.toml"

[context_vars.tenant]
required = true
format = "slug"

[context_vars.workspace]
required = true
format = "slug"

[targets.ubuntu]
name = "{image_slug}-{context.tenant}-{context.workspace}"

[targets.ubuntu.workspace]
path = "workspaces/{context.tenant}/{context.workspace}"
```

Supply the values before the subcommand. Inspect the resolved target
without starting a container.

```bash
aw-gateway --config ./context.toml --context tenant=acme --context workspace=web targets --json
```

The `container` field should be `aw-gateway-ubuntu-base-acme-web`.
Alternatively, pass `--context-file PATH` with a JSON object such as
`{"tenant":"acme","workspace":"web"}`. Use up to 64 declared keys and
64 KiB per file. Keys and values are slugs of 1–64 lowercase ASCII letters,
digits or hyphens, with no leading, trailing or consecutive hyphens.
Gateway rejects duplicate keys within and across files and flags, unknown
keys, malformed pairs, invalid slugs, unreadable or oversized files and
non-string JSON values.

Context appears in session metadata, runtime labels and status. Keep it
free of secrets. The values are available in the [template fields](#template-variables)
listed below. Gateway does not automatically forward them as launch inputs,
arguments or environment variables.

Supply required values for runtime operations, including `status --all`.
An empty context excludes scoped sessions from ordinary status and access.
`targets` accepts partial context for discovery. Local
[`reconcile`](lifecycle.md#recovering-interrupted-cleanup) without a context
filter considers all recorded contexts.

## Container identity

Podman defaults to the host account and home. Docker, Colima and Apple
Container default to `root` and `/root`. Set `container_user` and
`container_home` for a different account. The `identity.session_user`
and `identity.session_home` fields take precedence over those settings.
A literal `session_user` requires explicit `session_uid` and `session_gid`.
Otherwise the numeric IDs default to the host user's. The default session
shell is `/bin/bash`.

This excerpt from the [Docker example](../examples/docker/gateway-local.toml)
lets bootstrap prepare the session account inside the container.

```toml
[targets.ubuntu.identity]
bootstrap_user = "root"
session_user = "{user}"
session_uid = "{uid}"
session_gid = "{gid}"
session_home = "/home/{user}"
session_shell = "/bin/bash"
```

The bootstrap user defaults to `root`. Podman uses `0:0` for bootstrap,
passes the session account to the engine with `--passwd-entry` and skips
the bootstrap account setup. The session home must render to an absolute
path. Without bootstrap, the requested identity must already work in the
image and runtime.

## Workspaces and control sockets

`workspace.path` is a host path. Relative paths resolve under the user's
home directory. The default `"workspace"` therefore mounts `~/workspace`
at the session user's home inside the container. Set `container_path` to
mount it elsewhere and keep the same home. Choose a dedicated directory
with only the files you intend to share.

```toml
[target_defaults.workspace]
path = "workspaces/{target}"
container_path = "/work"
state_dir = ".aw-gateway"
cleanup = "never"
```

`workspace.state_dir` defaults to `.aw-gateway` under that directory on
both sides. Use a relative path without `..` components, `~` or a `~/`
prefix. The state directory holds generated agent configuration and
managed SSH keys. For the conventional `container-sshd` service, Gateway
sets `AW_SSHD_AUTHORIZED_KEYS_FILE` to the corresponding guest path.
The example SSH helper applies it automatically. Avoid whitespace and
`#` in that path. Changing the recorded workspace layout prevents reuse
of existing containers. [Workspace cleanup](lifecycle.md#workspace-cleanup-and-cancellation)
defaults to `never`.

### Additional mounts

Use `[[target_defaults.container_mounts]]` or
`[[targets.NAME.container_mounts]]` for extra bind mounts such as helper
binaries, configuration or certificates. Each mount takes a host `source`,
an absolute guest `target` and a `mode` of `"ro"` (default) or `"rw"`.
Gateway rejects world-writable sources for read-write mounts. Rendered
paths cannot contain `:` or `,`, including on generated workspace and
control socket mounts. Use [host socket exposures](#host-socket-exposures)
for Unix sockets.

Optional `selinux_relabel` accepts `"none"`, `"shared"` or `"private"`.
By default, Podman uses private relabeling. Docker and Colima skip
relabeling. Apple Container accepts only omission or `"none"`. Use
`"none"` for administrator-labeled sources that rootless Podman cannot
relabel. Leave generated mounts at their runtime defaults.

### Agent and SSH sockets

Gateway uses a short, private host directory when the agent control
socket or SSH socket bridge is active. It bind-mounts this directory
into the container, generates the socket paths and cleans up the runtime
leaf directory on stop or removal. These are the defaults.

```toml
[target_defaults.control_sockets]
host_dir = "/run/user/{uid}/aw-gateway/{runtime_id}"
container_dir = "/run/aw-gateway"
```

Both directories must render to absolute paths. End `host_dir` with a
dedicated `{runtime_id}` component. For fixed targets this is the target
name. For ephemeral targets it is the session ID. [Owner targets](owner.md)
also accept a final `{container_name}` component, with `owner.sock` on the
host and `g/agent.sock` in the mounted subdirectory. Keep paths short so
`agent.sock` and `ssh.sock` fit the platform's Unix socket limit.
If different contexts can run the same target concurrently, include
the context variables in the parent path to separate their sockets.

If `/run/user/{uid}` is unavailable or unwritable, set a private,
user-owned path under `[target_defaults.control_sockets]` or
`[targets.NAME.control_sockets]`, for example
`host_dir = "{home}/.cache/aw-gateway/sockets/{runtime_id}"`.
The [Colima](guides/colima.md) and [Apple Container](guides/apple-container.md)
published-port examples disable the agent control socket and use SSH
readiness, so they need no host socket mount.

### Host socket exposures

Use this map to expose an existing host listener at one guest path.
For example, the [Apple host proxy](../examples/apple-container/gateway-host-proxy.toml)
uses separate HTTP and HTTPS listeners.

```toml
[target_defaults.host_socket_exposures.transparent_http]
host_path = "/Users/example/Library/Application Support/AW Gateway/runtime/transparent-http.sock"
container_path = "/run/acl-proxy/transparent-http.sock"
selinux_relabel = "none"
```

Gateway checks the final source component without following symlinks,
requires an existing Unix socket and rejects collisions with broader
managed mounts. Before reporting readiness it checks the guest socket
type and access as `user` (default `root`). This setting controls only
the probes. Set `selinux_relabel` explicitly on every exposure.

| Runtime | `selinux_relabel` | Behavior |
| --- | --- | --- |
| Apple Container 1.1+ | `none` | A Unix socket relay over vsock reconnects by path (`path_reconnect`). |
| Local Linux Docker and Podman | `none`, `shared`, `private` | The bind mount pins the current socket inode (`pinned_inode`). Recreate the container if a new listener replaces that inode. |

Colima, VM-backed Docker or Podman and remote daemons are unsupported.
Each later definition of the same exposure key replaces the whole entry,
including across `extends`. Status JSON reports the behavior and a sanitized
failure category.

## Container and session environment

The following target excerpt sets a non-secret locale for container
startup and managed sessions. It also forwards selected variables from
the host process to managed commands.

```toml
[targets.ubuntu]
session_env_inherit = ["GIT_ASKPASS", "GIT_TERMINAL_PROMPT"]

[targets.ubuntu.container_env]
LANG = "C.UTF-8"

[targets.ubuntu.session_env]
LANG = "C.UTF-8"
```

- Gateway passes `container_env` when creating the container.
  `[targets.NAME.runtime].extra_run_args` supplies additional engine
  arguments at creation. Check [network and resource restrictions](resources.md)
  before adding flags. Gateway reserves the label
  `io.aw-gateway.core-services.v1` even when no services opt in.
- Gateway uses `session_env` for managed commands and writes it to the
  generated SSHD session environment snippet for the example SSH helper.
- `session_env_inherit` copies named variables present in the Gateway
  process at command execution. It does not populate the creation
  environment or SSHD snippet. Missing values are skipped. Invalid UTF-8
  produces a warning and the value is skipped. Duplicate names across
  defaults, templates and the target fail validation.

For managed commands, later values override earlier ones in this order.

1. Built-in `SHELL` and `PATH`
2. Present `session_env_inherit` values
3. Explicit `session_env`
4. [Launch](launches.md) `env`
5. The current launch step's `env`, for that step only

A persistent HTTP daemon shares one host process environment across
callers. Use inherited variables for non-secret settings. Inheriting
`SHELL` or `PATH` can override the intended guest defaults.

Gateway normally supplies runtime exec values through the runtime
process environment and passes just the names on the command line.
For names that can affect the host runtime client, including `PATH`,
`LD_PRELOAD` and `DOCKER_HOST`, the runtime receives explicit
`KEY=value` arguments. Their values can appear in host process listings.
See [identity token handling](access-flow.md#identity-tokens) for the
separate credential rules.

## Templates and includes

Gateway applies built-in defaults, `[target_defaults]`, templates listed
in `use` from left to right, then the concrete container target. Templates
can use other templates. Gateway resolves dependencies first and rejects
cycles and unknown names. It can apply a common dependency more than once.
For `network_enabled`, `resources`, `vars` and `preserve_ssh_core_limit`, it applies each template
only once per target. Modal uses a separate template graph with the same
once-per-target rule for all fields.

This example adds an ephemeral target to the
[Podman runtime-exec configuration](../examples/podman/gateway-runtime-exec.toml).
Save the file beside `examples/` so the relative path resolves. The
`review` template combines the base image and cleanup policy. Save any
needed output before the session ends. The target uses the host account
with `/work` as its home in the container.

```toml
extends = "examples/podman/gateway-runtime-exec.toml"

[target_templates.ubuntu-runtime]
image = "aw-gateway/ubuntu-base"
container_home = "/work"
access.method = "runtime_exec"

[target_templates.review-ephemeral]
mode = "ephemeral"
ephemeral_name = "review-{session_id}"
stop_when_idle = true
remove_on_stop = true

[target_templates.review-ephemeral.idle_cleanup]
owner = "gateway"
action = "exit_container"

[target_templates.review]
use = ["ubuntu-runtime", "review-ephemeral"]

[targets.review]
use = ["review"]

[targets.review.workspace]
path = "{home}/.cache/aw-gateway/workspaces/{target}-{session_id}"
cleanup = "always"
```

For container template and target overrides, most fields replace earlier
values individually. Environment maps merge by key. `container_mounts`
and `session_env_inherit` append. `runtime.extra_run_args` replaces the
whole list. A same-name service replaces the earlier service in place.
See [step ordering](lifecycle.md#startup-and-shutdown-steps) for lifecycle,
host and bootstrap steps. Selecting `runtime_exec` clears inherited
`local_ssh`, the SSH bridge and the `container-sshd` service. You cannot
enable them in the same layer as `runtime_exec`.

### Include files

Set `includes` at the top of a root file, before any table headers, to
split target and launch definitions into separate files.

```toml
includes = ["/etc/aw-gateway/config.d/*.toml"]
```

Each glob must match at least one file. Paths are relative to the file
that declares them unless absolute. Gateway sorts matches lexicographically
and processes nested includes. It rejects cycles, duplicate definitions,
unknown fields and partial overrides.

Include files may contain only `includes`, `[target_templates.NAME]`,
`[launch_templates.NAME]`, `[targets.NAME]` and `[launches.NAME]`.
Keep `schema_version`, `default_target`, `extends`, controller settings,
policy, context and defaults in root files.

### Config composition order

Gateway composes the includes for each root file before merging roots.
It validates the merged configuration and then resolves templates.

```mermaid
flowchart TD
    selected["Selected root config: flag, env, user, or system"]

    selected --> selectedIncludes["Compose selected root includes"]
    selectedIncludes --> hasExtends{"extends?"}

    hasExtends -- no --> selectedReady["Selected root value"]
    hasExtends -- yes --> parent["Load parent root config"]

    parent --> parentIncludes["Compose parent includes"]
    parentIncludes --> parentExtends{"parent extends?"}
    parentExtends -- yes --> ancestor["Repeat for ancestor roots"]
    ancestor --> mergeAncestors["Merge ancestors base-to-child"]
    parentExtends -- no --> mergeParent["Parent root value"]
    mergeAncestors --> mergeParent

    mergeParent --> mergeRoot["Merge parent root into selected root"]
    selectedReady --> validate["Deserialize and validate gateway schema"]
    mergeRoot --> validate

    validate --> effectiveTargets["Resolve effective targets"]
    validate --> effectiveLaunches["Resolve effective launches"]

    effectiveTargets --> runtime["Runtime, CLI, SSH, HTTP use effective config"]
    effectiveLaunches --> runtime
```

### Root config extends

A root config can inherit another root by absolute or relative path.

```toml
extends = "/etc/aw-gateway/gateway.toml"
```

A relative path resolves from the declaring file. Use a single file,
without globs. Gateway follows up to 64 root files, rejects cycles and
merges the deepest base first. It removes `includes` and `extends` from
each root before merging.

These rules apply to root inheritance.

- Tables normally merge by key. Each service `env.<NAME>` replaces its
  inherited value as a whole.
- An extending root can omit an inherited target or template `kind`.
  Changing the kind of an existing declaration fails validation.
- Each `target_defaults.vars.NAME`, `targets.*.vars.NAME` or
  `target_templates.*.vars.NAME` replaces a complete variable declaration.
  Other names survive. Resource fields merge individually. Launch variable
  fields merge individually.
- Each same-key `host_socket_exposures` entry replaces the entire inherited
  entry. Specify all required fields, including `selinux_relabel`.
- `container_agent.access_flow_relay` replaces the entire inherited relay in
  both root inheritance and target overlays. Include all required routes
  and lifecycle settings.
- Scalars and ordinary arrays replace the inherited value. This includes the
  independent `container_agent.access_flow_execution_context` scalar,
  `container_mounts`, runtime argument arrays, command arrays, dependency
  arrays, allow-list arrays, and launch variable value arrays.
- Named service arrays merge by `name` at `target_defaults.container_agent.services`,
  `target_templates.<name>.container_agent.services`, and
  `targets.<name>.container_agent.services`.
- Named step arrays merge by `name` for target lifecycle, host, and container
  bootstrap steps, and for launch `steps` in launch defaults, templates, and
  launches.

Named arrays preserve inherited order and append new child entries.
Across `extends`, Gateway matches lifecycle steps by name alone. The later
target overlay matches by phase and name. Apply `enabled = false`, `before`
or `after` in a target layer to remove or order inherited target steps.
These controls do not delete or reorder entries across `extends`. Launch
steps support replacement by name and appending new steps.

## Template variables

Template variables are scoped to the phase that renders a field. Loader paths
and configuration identifiers remain literal. In the table, `target` stands
for an effective container or Modal target.

| Field group | Render phase | Supported variables |
| --- | --- | --- |
| Modal `target.resources.cpu`, `cpu_limit`, `memory_mib`, `memory_limit_mib` | Local `up` at creation | One complete `{var.<name>}` referencing a target enum |
| Container `target.resources.cpu_limit`, `memory_limit_mib` | Container creation | One complete `{var.<name>}` referencing a target enum |
| `target.identity.*` | Gateway identity resolution | `{user}`, `{uid}`, `{gid}`, `{home}` |
| `target.container_home` | Gateway identity resolution | `{user}`, `{uid}`, `{gid}`, `{home}` |
| `target.name`, `target.ephemeral_name` | Gateway container identity | `{image_slug}`, `{session_id}` for ephemeral names, and declared `{context.<name>}` keys |
| `target.workspace.path` | Gateway target resolution | `{user}`, `{uid}`, `{gid}`, `{home}`, `{target}`, `{image}`, `{image_slug}`, `{session_id}`, and declared `{context.<name>}` keys |
| `target.workspace.container_path` | Gateway workspace runtime resolution | `{user}`, `{uid}`, `{gid}`, `{container_user}`, `{container_home}`, `{target}`, `{image}`, `{image_slug}`, `{container_name}`, `{session_id}`, and declared `{context.<name>}` keys |
| `target.workspace.state_dir` | Gateway workspace runtime resolution | `{user}`, `{uid}`, `{gid}`, `{target}`, `{image}`, `{image_slug}`, `{container_name}`, `{session_id}`, and declared `{context.<name>}` keys |
| `target.container_env`, `target.session_env`, `container_mounts` source and target, `host_socket_exposures` paths and user, `target.runtime.extra_run_args`, bootstrap entrypoint and agent program, bootstrap step user and command | Gateway runtime resolution | Gateway variables except `{container_pid}` |
| `target.session_env_inherit` | Gateway runtime resolution | Environment variable names only |
| `target.lifecycle_steps[].command` | Gateway lifecycle execution | All Gateway variables. `{container_pid}` is unavailable at pre-start. |
| `target.host_steps[].command` and command or HTTP URL health checks | Gateway host-step execution | All Gateway variables, including `{container_pid}` |
| `container_agent.access_flow_relay.routes[].transport.path` (Unix, Gateway config only) | Gateway agent config generation | Gateway variables except `{container_pid}` |
| `container_agent.services[].user` in gateway config | Gateway-managed agent config render | `{container_user}` |
| `container_agent.services[].command`, `cwd`, literal env `value`, env `file` paths, and health-check URL | Container-agent service execution | `{container_state_dir}` |
| `container_agent.control_socket` and `ssh_bridge.socket` in standalone agent config | Container-agent startup | `{container_state_dir}` |
| `launch.cwd`, `launch.command`, `launch.env`, and container `launch.steps[]` command/cwd/env | Launch execution | Launch `{var.<name>}` and, for containers, launch built-ins |
| `client_config.inner_alias_template`, `container_host_template`, `default_identity_dir` | Client config generation | `{user}`, `{home}`, `{container_user}`, `{container_home}`, `{workspace}`, `{state_dir}`, `{target}`, `{image}`, `{image_slug}`, `{container_name}`, `{container_state_dir}`, `{container_state_dir_in_container}`, `{session_id}`, `{host}` |
| `target.control_sockets.host_dir`, `target.control_sockets.container_dir` | Gateway runtime socket resolution | `{user}`, `{uid}`, `{gid}`, `{home}`, `{target}`, `{image}`, `{image_slug}`, `{container_name}`, `{session_id}`, `{runtime_id}`, and declared `{context.<name>}` keys |
| `logging.directory` | Gateway logging startup | `{user}`, `{uid}`, `{gid}`, `{home}`, `{workspace}`, `{state}`, `{state_dir}`, and declared `{context.<name>}` keys |
| Container-agent `logging.directory` | Container-agent logging startup | `{container_state_dir}` |
| `runtime.docker_host` | Runtime initialization | `{user}`, `{home}` |

Gateway variables are `{user}`, `{uid}`, `{gid}`, `{home}`, `{container_user}`,
`{container_home}`, `{workspace}`, `{state}`, `{state_dir}`, `{target}`,
`{image}`, `{image_slug}`, `{container_name}`, `{container_state_dir}`,
`{container_state_dir_in_container}`, `{session_id}` and `{container_pid}`.
Container launch built-ins use the values available at launch time.
See [named launches](launches.md) for `{args}` and caller variables.

- `{uid}` and `{gid}` are the host IDs in identity, `workspace.path`,
  control socket and logging settings. Runtime commands,
  `workspace.container_path` and `workspace.state_dir` use the session
  user's numeric UID and GID.
- In runtime commands, `{state}` is the workspace state directory on the
  host and `{state_dir}` is the user's Gateway state directory.
  `{container_state_dir}` names the instance directory on the host.
  `{container_state_dir_in_container}` names its guest counterpart. In
  standalone agent fields, `{container_state_dir}` is the guest directory.
- `{session_id}` requires an ephemeral session. Fixed targets reject
  `--session-id`. Use `{container_pid}` only when the runtime supplies a
  host PID.
- `target.container_home` must render to an absolute path. A literal
  leading slash or `{home}` as the leading component works.
- Service environment `value` and `file` fields interpolate by default.
  Set `interpolate = false` for literal text.

## Logging

By default, Gateway and the agent log at `info` to stderr. The
`--log-level` flag overrides `AW_GATEWAY_LOG_LEVEL` or
`AW_CONTAINER_AGENT_LOG_LEVEL`, which override the file's `level`.
To send Gateway logs to rotating JSON files, set a directory.

```toml
[logging]
level = "info"
directory = "{state}/logs/gateway"
max_bytes = 104857600
max_files = 5
console = false
```

Gateway resolves `{workspace}` from workspace defaults before it selects
a target. In the logging directory only, both `{state}` and `{state_dir}`
refer to that default workspace's state path. Keep those defaults literal
if you use them for logging. Gateway does not expand nested variables
there. With the built-in workspace defaults, follow the example log with
`tail -F ~/workspace/.aw-gateway/logs/gateway/aw-gateway.log`.

- File logging takes precedence over the console setting. Directories use
  mode `0700` and active log files use `0600`. The example uses the default
  rotation limits of 100 MiB and five rotated files. `max_bytes` counts
  bytes and `max_files` accepts 0–1024. Set `max_files = 0` to disable
  rotation.
- Without a directory, `console = false` suppresses ordinary console
  logging. `connect` uses stderr for diagnostics. `cp`, Modal `run` and
  Modal `launch` suppress console logs to preserve streams. `reconcile`
  uses the fallback console logger. Errors can still reach stderr.
- For standalone agent file logging use a directory such as
  `"{container_state_dir}/logs/agent"`. The file is `aw-container-agent.log`.
  Gateway generates agent configurations with default logging settings.
  Supervised service stdout and stderr use separate rotating files under
  container state. See [container agent services](services.md).
