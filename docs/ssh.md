# SSH and local access

[AW Gateway](../README.md) · [Documentation](README.md)

Choose the access path before installing keys.

| Client | Connection |
| --- | --- |
| [Managed host](#connect-through-a-managed-host) | Host SSH authenticates the account. A generated proxy command runs Gateway `connect` for a second SSH connection to the container. |
| [Local SSH](#local-ssh-listeners) | A foreground Gateway listener proxies to a Unix socket or a loopback-published port. |
| [Direct SSH](#direct-ssh) | The client connects to a runtime-published port without a Gateway listener. |
| [Runtime exec](#local-workstation-mode) | Gateway invokes the runtime directly. No SSH client, keys or container SSH service are needed. |

See [transfer policy](#transfer-policy-and-dispatch-permissions) before
allowing file transfers or shell commands. Modal supports only the
[local CLI](guides/modal.md).

To let developers enable core files in managed SSH sessions, see
[`preserve_ssh_core_limit`](services.md#core-limits-for-development).
This applies to all logins through the container daemon. A command
dispatched by host SSH directly to runtime exec uses the engine's limits.

## Connect through a managed host

Follow the [Podman](guides/podman.md) or [Docker](guides/docker.md)
guide first. The remote profiles expect an `ubuntu` target, a system
configuration at `/etc/aw-gateway/gateway.toml` and a host binary at
`/opt/aw-gateway/bin/aw-gateway`. Set `client_config.host` to the SSH
name your workstation uses for the host. The default is `localhost`.

On the workstation, replace `dev.example.com` with that name. Configure
the host user and outer key in your normal SSH config. Verify the host
key and the account's access before proceeding. Both examples assume a
workstation key pair at `~/.ssh/id_ed25519`. Only its **public** half
goes to the server. Use a new output path for the client configuration.

```bash
host=dev.example.com
client="$HOME/.ssh/aw-ubuntu.conf"
```

**For an account with a host shell**, run the full program on the host.
The generated `ProxyCommand` runs `aw-gateway connect ubuntu` without
`--config`. Check that normal [config lookup](configuration.md) selects
the same file or add the explicit path before `connect` in the saved
proxy command.

```bash
ssh "$host" '/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml add-container-key ubuntu --public-key -' < ~/.ssh/id_ed25519.pub
ssh "$host" '/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml client-config ubuntu' > "$client"
```

**For an account under Gateway `ForceCommand`**, send only the actions.
The host SSH daemon selects the program and configuration.

```bash
ssh "$host" 'add-container-key ubuntu --public-key -' < ~/.ssh/id_ed25519.pub
ssh "$host" 'client-config ubuntu' > "$client"
```

`add-container-key` registers the public key in workspace state.
`client-config` prints the configuration and writes it under
`<state>/ssh/config` on the host. It creates no keys. The generated
alias omits `User`. It includes `IdentityFile` and `IdentitiesOnly yes`
only if you pass `--identity-file` with a client-side path.

Review the file before using it. The generated inner alias sets
`StrictHostKeyChecking no` and `UserKnownHostsFile /dev/null`, so it
does not pin the container's host key. Keep host verification enabled
for the outer SSH connection. If the container account differs from
your workstation login, add `User` under `Host aw-ubuntu`. The Linux
remote profiles use the host login name inside the container.

```bash
ssh -F "$client" -i ~/.ssh/id_ed25519 aw-ubuntu 'id && pwd'
sftp -F "$client" -i ~/.ssh/id_ed25519 aw-ubuntu
```

For VS Code and other SSH clients, include the reviewed file from
`~/.ssh/config` with `Include ~/.ssh/aw-ubuntu.conf` before broader
host rules. You can then use `ssh aw-ubuntu` without `-F`.

### Managed keys

An operator can run `client-bundle ubuntu` to generate or reuse an inner
key pair. Gateway prints the **directory on the Gateway host** that holds
the private key, public key and `ssh_config`. Protect that directory.
If transferring the bundle to a client, match the identity path in the
config to the private key's location. `--rotate-key` replaces the managed
key pair and adds the new public key. Revoke the old authorized key
separately.

### Host SSH dispatch

Keep a normal login shell such as `/bin/bash` for the host account.
Apply a rule like the [example Match block](../examples/podman/sshd-match-restricted.conf)
only to the intended group. Pass the system configuration explicitly.
The host daemon gives Gateway the requested command in
`SSH_ORIGINAL_COMMAND`.

**Omitting `ssh_dispatch.enabled_actions` enables every Gateway action.**
The host `Match` block limits OpenSSH features. Use an explicit action
list to limit what Gateway can do. Both `allow_interactive_shell` and
`allow_container_commands` default to `true`. Turning them off leaves
explicitly enabled actions available.

- With a terminal and no command, `allow_interactive_shell = true` runs
  `/usr/bin/bash` in the default container through the runtime.
- Enabled Gateway actions run through the dispatcher. Disabled or
  malformed reserved actions are rejected. `connect` opens the byte
  stream for the container SSH client.
- Other commands run via `/usr/bin/bash -lc` in the default container
  when `allow_container_commands` is true. For example, `ssh "$host" id`
  prints the guest identity.

Check the active actions with `ssh "$host" help` when enabled. The
Podman and Docker remote examples allow `help`, `targets`, `up`, `status`,
`stop`, `set-default`, `show-default`, `reset-default` and `connect`.
They also allow `add-key`, `add-host-key`, `add-container-key`,
`client-config` and `client-bundle`. **Both `add-host-key` and `add-key`
can authorize new login keys for the host account.**

Use the same ID with `up box --session-id job`, `status box --session-id job`,
`run box --session-id job -- pwd` and `stop box --session-id job`.
SSH `status` returns JSON. Use `status --all` to list containers. Select sizes with
[local `up --var`](resources.md#container-resource-limits).

For example, this restricted dispatcher allows discovery and status.
It disables interactive login, command passthrough, key changes and
container SSH access through this dispatcher.

```toml
[ssh_dispatch]
enabled_actions = ["help", "targets", "status"]
allow_interactive_shell = false
allow_container_commands = false
```

## Local workstation mode

For a local shell or command without SSH, use the
[quickstart](../README.md#run-a-command-in-a-workspace) or set
the target's access method as shown below.

```toml
[targets.default.access]
method = "runtime_exec"
```

Runtime-exec targets do not expose container SSH, do not generate SSH client
config, and do not support SCP, SFTP, VS Code Remote-SSH, `connect`,
`add-key`, `add-container-key`, `client-config`, or `client-bundle`.
`add-host-key` remains available because it only mutates the host user's SSH
configuration. Runtime-exec targets do support `up`, `run`, `shell`, `launch`,
`launches`, `status`, `status --all`, `targets`, `stop`, and `remove` through
the host container runtime. They cannot be used when the effective
`container_agent` configuration consumes a deployment identity bearer because
container runtimes retain launch environments in metadata and runtime-exec
sessions can inherit them, bypassing the agent's read-and-clear boundary. Use
SSH access for targets with bearer-authenticated Access Flow presentation or
approved service identity inheritance.

Open a shell with `aw-gateway --config examples/podman/gateway-quickstart.toml shell demo`
after preparing the example. The shell comes from `identity.session_shell`.

## Local SSH listeners

Keep `up` running and connect from a second terminal. See the local SSH
steps for [Podman](guides/podman.md), [Docker](guides/docker.md),
[Colima](guides/colima.md) or [Apple Container](guides/apple-container.md)
for key enrollment and client setup. A loopback listener can reach the
agent's SSH bridge over a Unix socket.

```toml
[targets.default.local_ssh]
mode = "listen"
backend = "socket"
readiness = "agent_control"
host = "127.0.0.1"
```

Docker, Colima, and Apple Container profiles can use a published loopback port
as the gateway's backend for container SSH:

```toml
[targets.default.local_ssh]
mode = "listen"
backend = "published_port"
readiness = "ssh_only"
host = "127.0.0.1"

[target_defaults.container_agent]
enabled = true
control_socket = false
```

Use `control_socket = false` when the host gateway only needs the published
SSH port. This lets `aw-container-agent` supervise services without creating an
unused Unix socket on a Docker/Colima bind mount or Apple container guest bind
mount. Docker and Colima ask the runtime for the mapped port after startup;
Apple Container uses an explicit preallocated loopback port. Apple Container
targets can alternatively use `access.method = "runtime_exec"` to avoid
publishing an SSH port entirely.

## Direct SSH

Local workstations that want SSH/SCP/SFTP/VS Code to connect directly to the
runtime-published container SSH port can use direct mode:

```toml
[targets.default]
mode = "fixed"
stop_when_idle = false

[targets.default.local_ssh]
mode = "direct"
backend = "published_port"
readiness = "ssh_only"
host = "127.0.0.1"
# Optional. If omitted, aw-gateway allocates and persists an explicit
# loopback host port when the container is created.
# port = 40222

[targets.default.idle_cleanup]
owner = "none"
action = "none"
```

Direct mode starts or reuses the fixed target with `up`, waits for SSH
readiness, records the loopback endpoint, and exits. `client-config` run on
the gateway host emits SSH config with `HostName 127.0.0.1` and the direct
published port, without a `ProxyCommand`. SSH-dispatched `client-config` and
`client-bundle` reject direct mode because `127.0.0.1` would refer to the
client workstation, not the gateway host. `stop` preserves the endpoint state
for the fixed container; `remove` deletes it.

Direct SSH sessions bypass the gateway listener and the agent SSH bridge, so
agent-owned idle cleanup cannot observe active SSH/SCP/SFTP sessions. Direct
mode rejects `stop_when_idle = true` and agent-owned idle cleanup. If a base
config or target default enables agent cleanup, override it with
`owner = "none"` and `action = "none"` for the direct target.

The container SSH server must listen on the container network interface for
runtime port publishing to work. The Docker and Podman examples keep sshd bound
to container loopback by default for bridge-only deployments; direct published
port configs that use `start-container-sshd` can opt in by adding this env value
to the existing `container-sshd` service entry:

```toml
[target_defaults.container_agent.services.env.AW_SSHD_LISTEN_ADDRESS]
value = "0.0.0.0"
```

On macOS, non-interactive SSH sessions may not include user-local package
manager paths. If the Docker CLI used for Colima is not on the SSH session
`PATH`, set `[runtime].program` to an absolute path.

## Local SSH settings

A `local_ssh` table defaults to `proxy_command`, `socket`,
`agent_control` and `127.0.0.1`. The port is optional.

| Field | Values | Purpose |
| --- | --- | --- |
| `mode` | `proxy_command`, `listen`, `direct` | Generate `ProxyCommand` client config, bind a loopback gateway listener, or expose direct loopback SSH config for a runtime-published container port. |
| `backend` | `socket`, `published_port` | Connect to the container agent SSH bridge socket or to a runtime-published SSH port. |
| `readiness` | `agent_control`, `ssh_only` | Wait for the agent control socket or only for SSH reachability. |
| `host` | IP address | Listener or direct client address. Listen mode allows loopback addresses; direct mode requires `127.0.0.1`. |
| `port` | TCP port | Listener port in listen mode, or direct published SSH host port in direct mode. |

With `mode = "listen"` and a published port, the listener forwards the connection.

```text
ssh client -> aw-gateway local listener -> Docker published port -> container:22
```

In direct mode there is no gateway listener in the data path:

```text
ssh client -> runtime-published loopback port -> container:22
```

For a local `proxy_command` profile the generated proxy runs
`aw-gateway connect` directly on the workstation. Without a `local_ssh`
table, the proxy uses SSH to reach the managed host.

## Transfer policy and dispatch permissions

Container SSH transfer policy is independent for SFTP and legacy SCP:

```toml
[target_defaults.container_ssh.transfer]
sftp = "allow"        # allow | deny
legacy_scp = "allow"  # allow | deny | inbound | outbound
```

Target transfer policy overlays the default transfer table field-by-field, so
set only the fields that differ for that target:

```toml
[targets.internal.container_ssh.transfer]
sftp = "deny"
legacy_scp = "outbound"
```

When `sftp = "deny"`, `start-container-sshd` removes the SFTP subsystem from
the runtime SSHD config. Modern OpenSSH SCP uses SFTP, so that blocks both. The
helper also adds a container-side `ForceCommand` that runs
`aw-ssh-command-filter` whenever either SFTP or legacy SCP policy is
restrictive, so exec-form `sftp-server` and denied legacy SCP server commands
are checked by the same policy boundary. Legacy SCP inbound means upload into
the container (`scp -t`); outbound means download from the container
(`scp -f`). SFTP has only allow/deny because the SFTP subsystem is a
bidirectional protocol channel rather than separate upload/download server
commands.

Container-side `aw-ssh-command-filter` implements the SFTP exec-form and legacy
SCP checks. Direct denied transfer-server commands are rejected. Shell
composition remains available, but a best-effort lexical scan also rejects
composed commands containing a recognizable `scp -t`, `scp -f`,
`internal-sftp`, or `sftp-server` invocation that the configured policy denies.
The scan covers common chaining, substitution, wrapper, and shell re-entry forms
without attempting to implement a complete shell parser. Install or mount the
binary alongside the agent whenever transfer policy may deny or direction-limit
file transfer.

This filter is a best-effort policy control to discourage casual `scp`/`sftp`
use, **not a security boundary**. The lexical scan is deliberately
non-exhaustive, and any user permitted to run commands over the container SSHD
can still move data by other means — for example streaming a file over an
ordinary command's stdin or stdout (`cat > file`, `cat file`). Use
transfer policy to enforce a stated "do not transfer files" convention; do not
rely on it to contain a motivated or compromised user. Review all command and network access separately.

The [host dispatcher](#host-ssh-dispatch) checks the requested SSH
command against the default transfer policy before dispatch. Per-target
overrides affect the container SSHD and cannot relax that host check.
Gateway actions such as `run` use the host runtime directly and never
pass through the container SSHD filter.

For management-only SSH access, start with the restricted action list
above. Leave out `run` to prevent arbitrary execution via that action and
`connect` to disallow full container SSH sessions. Leave out `launch`
to prevent starting workflows, `launch-show` to withhold implementation
details and `launches` to withhold the list of workflows and their inputs.
