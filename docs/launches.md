# Named launches

[AW Gateway](../README.md) · [Documentation](README.md)

A launch runs a configured command on a named target. Each invocation
resolves its own inputs. Use a launch to give callers a repeatable workflow
with a fixed executable, working directory and optional setup steps.

- [Try a launch](#try-a-launch)
- [Variables and arguments](#variables-and-arguments)
- [Setup steps](#setup-steps)
- [Defaults and templates](#defaults-and-templates)
- [Access and discovery](#access-and-discovery)
- [Execution and cleanup](#execution-and-cleanup)

## Try a launch

Use a copy of the [Podman](../examples/podman/gateway-runtime-exec.toml)
or [Docker](../examples/docker/gateway-runtime-exec.toml) configuration.
Both define a fixed `ubuntu` target. You can check and inspect the launch
before building the image. To execute it, first prepare the engine and
image following the [Podman](guides/podman.md) or [Docker](guides/docker.md)
guide. The command uses `/usr/bin/printf` in the guest. To use the
[quickstart target](../examples/podman/gateway-quickstart.toml) instead,
change `target = "ubuntu"` to `target = "demo"` in the report launch.

Append this block to the copy. Here we call the file `gateway.toml`.

```toml
[launches.report]
target = "ubuntu"
description = "Print a build label and any extra lines."
allow_args = true
command = [
  "/usr/bin/printf", '%s\n',
  "{var.project} build {var.build}", "mode={var.mode}", "debug={var.debug}",
  "{args}",
]

[launches.report.vars]
project = { type = "string", required = true, description = "Project name" }
build = { type = "number", default = 1 }
mode = { type = "enum", values = ["fast", "safe"], default = "safe" }
debug = { type = "boolean", default = false }
```

Inspect the configuration with the [host CLI](cli.md).

```sh
export AW_GATEWAY_CONFIG="$PWD/gateway.toml"
aw-gateway config validate
aw-gateway launches --json
aw-gateway launch show report --json
```

On a prepared host, run the launch.

```sh
aw-gateway launch report --var project=demo --var build=3 --var debug=true -- "Tests passed"
```

Expected output

```text
demo build 3
mode=safe
debug=true
Tests passed
```

The [HTTP request](http-api.md#run-a-launch) uses the same inputs.
For a launch bound to an ephemeral container, add `--session-id ID` before
`--` to choose the instance. For [Modal](guides/modal.md#run-a-build),
name the exact target on the concrete launch, start the VM with `up` and
pass its session ID. Modal uses only explicit templates and the launch
declaration. It excludes global launch defaults, steps and host built-ins.

## Variables and arguments

Use `{var.<name>}` for a caller variable and supply it with `--var name=value`.
Pass each name once. Launch and target variables are independent, even when
they share a name. Only local [`up --var`](resources.md#container-resource-limits)
selects target resources. Container built-ins such as `{workspace}`,
`{container_home}`, `{session_id}`, `{target}` and `{container_name}` stay
unprefixed. See [template variables](configuration.md#template-variables).

| Type | Accepted values |
| --- | --- |
| `string` | Text without NUL, LF or CR |
| `enum` | An exact match from `values`, with the same text restrictions |
| `boolean` | `true` or `false` |
| `number` | A finite number |

String defaults have the same restrictions as caller values. Optional
variables referenced in a template need a default. Unknown variables or
unprefixed caller variables such as `{project}` fail config validation.

Arguments after `--` are separate argv elements. An empty list supplies
no arguments. Each argument must be nonempty. For a list of arguments,
set `allow_args = true` and put exactly one `{args}` element in `command`
after the executable. It must occupy an entire element. Callers can pass
any options the program accepts at that position. Review the program and
its inputs before enabling this for remote callers.

## Setup steps

This separate example clones a repository before opening a shell. It
requires Git, Bash, access to the repository and an absent `repo` directory
under the guest home. A repeat invocation against the same checkout can
fail at the clone step. Choose an approved URL and branch.

```toml
[launches.repo-shell]
target = "ubuntu"
description = "Clone a repository and open a shell."
cwd = "{container_home}/repo"
env = { REPO_URL = "{var.repo}" }
command = ["/bin/bash", "-l"]

[launches.repo-shell.vars]
repo = { type = "string", required = true, description = "Git repository URL" }
branch = { type = "string", default = "main" }

[[launches.repo-shell.steps]]
phase = "post_ready"
location = "container"
name = "clone"
required = true
timeout = "5m"
cwd = "{container_home}"
command = ["git", "clone", "--branch", "{var.branch}", "--single-branch", "--", "{var.repo}", "repo"]
```

Treat `{var.*}` values as untrusted input, especially in host-side step
`command`, `cwd` and `env`. Pass values as separate arguments and avoid
shell interpolation. Avoid mapping caller strings into `HOME`,
`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `PATH`, `LD_PRELOAD`, runtime client
settings such as `CONTAINER_CONNECTION`, shell startup variables or language
loader paths. If a choice is necessary, use a small, reviewed enum.

## Defaults and templates

Use `[launch_defaults]` for settings shared by every container launch.
Apply named templates with ordered `use = [...]` lists. Gateway applies
defaults first, then templates in order, then the concrete launch. Templates
can use other templates. Cycles and unknown names fail validation.

Later scalar fields such as `target`, `cwd` and `description` override
earlier ones. `env` and `vars` merge by key and `steps` by name. A later
`command` replaces the whole previous command. See [composition
order](configuration.md#config-composition-order).

This standalone alternative creates a directory, changes into it and
lists its contents. It uses a template to specialize the directory view.
Adding the defaults to an existing file would also change other launches.

```toml
[launch_defaults]
target = "ubuntu"
cwd = "{container_home}"
env = { LC_ALL = "C" }

[[launch_defaults.steps]]
phase = "post_ready"
location = "container"
name = "prepare"
command = ["mkdir", "-p", "{container_home}/reports"]

[launch_templates.reports]
cwd = "{container_home}/reports"
command = ["ls"]

[launch_templates.detailed]
use = ["reports"]
command = ["ls", "-la"]

[launches.list-reports]
use = ["detailed"]
description = "List the reports directory."
```

## Access and discovery

[SSH dispatch](ssh.md) and the [HTTP API](http-api.md) each have their
own allow list. Grant `launches` to list launches and inputs, `launch-show`
to inspect implementation details and `launch` to execute them. Remote
callers can only discover and run container launches. For example, with
`report` configured on a managed SSH host and the actions enabled, run

```sh
ssh host launches
ssh host 'launch show report --json'
ssh host 'launch report --var project=demo --var build=3 --var debug=true -- "Tests passed"'
```

`launches --json` emits an array of summaries. Each includes `name`,
`target`, `allow_args`, optional `description` and a `vars` object keyed by
variable name with `type`, `required`, optional `default`, enum `values` and
optional `description`. `launch show NAME --json` adds target mode, the
fixed target's container name or pattern, `steps`, optional final `cwd`
and `env`, and final `command`. Ephemeral detail omits the container name.
Local Modal entries also include `kind = "modal"`.

## Execution and cleanup

For a container launch, Gateway performs these steps in order.

1. Load and validate the config and its includes, then resolve the launch.
2. Validate variables and passthrough arguments and apply defaults.
3. Resolve the target. Start or reuse it, check readiness and run the
   applicable target `host_steps`.
4. Run launch `post_ready` steps in TOML order.
5. Run the final command inside the ready container.
6. Drop the session marker and apply [session cleanup](lifecycle.md).

Container steps use the target session environment, then the rendered
launch `env`, then the rendered step `env`. Later values override earlier
ones. The final command gets the target session and launch environment.
Host steps inherit Gateway's process environment with the rendered step
`env` applied. They receive no launch `env` overlay.

Container session markers, status and new ephemeral container labels
record the launch name under `launch`. They omit resolved launch variables,
arguments and environment. Fixed and reused containers keep their existing
labels. Container status JSON includes nullable `launch` fields. Text status
prints `launch: <name>` when present and `status --all` includes a `LAUNCH`
column.
