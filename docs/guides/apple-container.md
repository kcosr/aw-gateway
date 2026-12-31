# Apple Container on macOS

[AW Gateway](../../README.md) · [Documentation](../README.md) ·
[Build and deployment](../deployment.md) · [SSH and local access](../ssh.md)

> [!WARNING]
> Apple Container support is experimental. Verify the CLI version,
> published ports and workload on the intended Mac before relying on it.

Apple `container` runs Linux containers as lightweight virtual machines.
Choose one profile.

- [Runtime exec](../../examples/apple-container/gateway-runtime-exec.toml)
  runs a shell or command through `container exec` without publishing SSH.
- [Local SSH](../../examples/apple-container/gateway-local.toml) supports
  OpenSSH, SCP, SFTP and VS Code Remote SSH.
- [Host proxy](../../examples/apple-container/gateway-host-proxy.toml)
  exposes two existing host Unix listeners to the Access Flow relay in
  `aw-container-agent`. This separate profile needs additional
  [proxy and CA setup](proxy.md#host-local-proxy-over-unix-sockets)
  and [firewall policy](firewall.md). Review all placeholder paths,
  including the socket paths, before using it.

Host socket exposures require Apple Container 1.1 or newer and use
host-to-container socket relays. Gateway does not use `--publish-socket`.

[Build Gateway](../../README.md#build) for macOS arm64 and the required
container helpers for Linux arm64. Use the same Git tag for both builds.
Run the commands from the macOS checkout root. If you made your own
[deployment packages](../../README.md#deployment-packages), work from the
macOS package root and use each package's `bin/` directory below.

## Requirements

- Apple silicon Mac.
- macOS 26 or newer.
- Apple `container` CLI 1.0.0 or newer on the non-interactive shell `PATH`, or
  an explicit `runtime.program`.
- Apple `container` CLI 1.1.0 or newer for targets with
  `host_socket_exposures`.
- Apple container system services started with `container system start`.
- macOS arm64 `aw-gateway` host binary.
- Linux arm64 `aw-container-agent` and `aw-container-bootstrap`. For SSH,
  also build `aw-ssh-command-filter` for Linux arm64.

Verify the runtime before starting the gateway.

```bash
container system start
container system version --format json
container system status --format json
```

`aw-gateway` runs the version and status checks before Apple runtime
operations. It does not run them during `config validate`, so Apple configs can
still be parsed on Linux CI hosts.

## Install the runtime files

The examples replace `/Users/example/aw-gateway` with `$HOME/aw-gateway`.
Use a dedicated directory and check the rendered paths. The local SSH
and runtime-exec examples share a fixed container name and workspace.
Before switching, save files you need from the container, close active
sessions and run `~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml remove ubuntu`
with the old config. This discards the container's writable layer and
retains the mounted workspace.

```text
~/aw-gateway/
  bin/
    aw-gateway
  etc/
    gateway.toml
  runtime/
    linux/
      aw-container-agent
      aw-container-bootstrap
      aw-ssh-command-filter  (SSH only)
      sshd_config_agent      (SSH only)
      start-container-sshd   (SSH only)
  workspace/
```

Use the macOS host build and a Linux arm64 build accessible from the Mac.
Set `LINUX_BIN_DIR` to the directory containing the Linux executables.

```bash
HOST_BIN_DIR="$PWD/target/release"
LINUX_BIN_DIR=/path/to/linux-arm64/target/release
install -d -m 0755 ~/aw-gateway/bin ~/aw-gateway/runtime/linux
install -m 0755 "$HOST_BIN_DIR/aw-gateway" ~/aw-gateway/bin/aw-gateway
install -m 0755 "$LINUX_BIN_DIR/aw-container-agent" \
  ~/aw-gateway/runtime/linux/aw-container-agent
install -m 0755 "$LINUX_BIN_DIR/aw-container-bootstrap" \
  ~/aw-gateway/runtime/linux/aw-container-bootstrap
```

## Build the image

Build the [Ubuntu image](../../examples/apple-container/Containerfile.ubuntu)
on the Mac.

```bash
container build \
  -t aw-gateway/ubuntu-base:latest \
  -f examples/apple-container/Containerfile.ubuntu \
  examples/apple-container
```

Bootstrap runs as root and sets up the session user with the host username,
UID and GID. The Ubuntu image removes the stock `ubuntu` user to avoid a
common UID conflict. Bootstrap can reuse a numeric GID under another group
name. If a UID already belongs to another user or a name conflicts, adjust
the image or set explicit values under `targets.ubuntu.identity`. Check
access to the mounted workspace after any change.

The image includes `bubblewrap`. The examples set `CODEX_HOME` to
`/var/lib/codex` and use `prepare-codex-home` to give the session user
ownership of that directory. Its contents are local to the container.

## Run without SSH

The runtime-exec profile uses the Linux bootstrap and agent with
`control_socket = false`. It omits the SSHD files and port. Validate
the config, open a shell and run a command after leaving the shell.

```bash
install -d -m 0755 ~/aw-gateway/etc
sed "s#/Users/example/aw-gateway#$HOME/aw-gateway#g" \
  examples/apple-container/gateway-runtime-exec.toml > ~/aw-gateway/etc/gateway.toml
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml config validate
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml up ubuntu --json
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml shell ubuntu
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml run ubuntu -- id
```

The example configures a 30-second grace period for gateway-owned idle
cleanup. Commands can take that long to return after the session ends.

## Set up local SSH

For SSH, have OpenSSH tools including `ssh-keygen` and a workstation key
pair available. These commands assume `~/.ssh/id_ed25519`. The
[startup helper](../../examples/apple-container/start-container-sshd) combines
[the base SSH configuration](../../examples/apple-container/sshd_config_agent)
with the managed authorized keys path, session environment and transfer
policy, then checks the result with `sshd -t`. The guest listens on
`0.0.0.0:22` so the runtime can forward to it.

The SSH profile uses `local_ssh.backend = "published_port"` and
`readiness = "ssh_only"`. Gateway allocates a loopback port before
`container run`, passes `--publish 127.0.0.1:<port>:22/tcp` and stores
that backend port in the target state directory for reuse. Clients
connect through a separate listener.

```text
SSH client -> Gateway loopback listener -> Apple loopback port -> container:22
```

With `LINUX_BIN_DIR` set as above, add the three SSH files, validate the
profile and start the listener.

```bash
install -m 0755 "$LINUX_BIN_DIR/aw-ssh-command-filter" \
  ~/aw-gateway/runtime/linux/aw-ssh-command-filter
install -m 0755 examples/apple-container/start-container-sshd \
  ~/aw-gateway/runtime/linux/start-container-sshd
install -m 0644 examples/apple-container/sshd_config_agent \
  ~/aw-gateway/runtime/linux/sshd_config_agent
install -d -m 0755 ~/aw-gateway/etc
sed "s#/Users/example/aw-gateway#$HOME/aw-gateway#g" \
  examples/apple-container/gateway-local.toml > ~/aw-gateway/etc/gateway.toml
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml config validate
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml up ubuntu --json
```

Leave `up` running. Its JSON includes the `local_ssh` loopback endpoint
and the `client_config` path. In another terminal, register your workstation
public key. Save a copy of the current listener config in your own SSH
directory with an unused filename. The generated config disables host
key checking for the container. Review it before connecting and refresh
it when the listener port changes.

```bash
gateway="$HOME/aw-gateway/bin/aw-gateway"
config="$HOME/aw-gateway/etc/gateway.toml"
client="$HOME/.ssh/aw-ubuntu.conf"
"$gateway" --config "$config" add-container-key ubuntu --public-key ~/.ssh/id_ed25519.pub
"$gateway" --config "$config" client-config ubuntu --identity-file ~/.ssh/id_ed25519 > "$client"
cat "$client"
```

Connect with the saved configuration.

```bash
ssh -F "$client" aw-ubuntu 'pwd && id && hostname'
sftp -F "$client" aw-ubuntu
```

Verify that `id` reports the expected session user. Use `scp -F "$client"`
for file transfers, or select the saved config in VS Code Remote SSH.
Press Ctrl-C in the first terminal to close the listener.

## Apple Container constraints

- Run the gateway on the Apple silicon Mac. WSL and Linux hosts are unsupported.
- Apple targets require the published-port backend for SSH. Set
  `container_agent.control_socket = false` when the agent is enabled.
- Do not configure Docker/Colima-specific `target.runtime.extra_run_args`.
  Runtime extra args are passed directly to `container run` and are not
  portable across runtimes.
- Container creation and runtime exec use Apple `--env KEY` host inheritance
  for gateway-provisioned environment values so values such as identity tokens
  are not placed in the runtime argv. Confirm this behavior with the mandatory
  `run_env_inherit` and `exec_env_inherit` fixture captures before relying on
  Apple runtime support. Host-runtime-sensitive names such as `PATH` still use
  explicit `KEY=value` runtime arguments so they cannot alter the runtime
  client process itself.
- Apple `inspect` output may not expose a host PID. Gateway templates that
  require `{container_pid}` fail clearly when the runtime does not provide it.
- Fixed-target stop/start reuse depends on Apple preserving the published host
  port. The gateway persists the selected port and reports remove/recreate
  guidance if a running target lacks the persisted state.
- Verify that your installed `container` version enforces read-only bind
  mounts for Gateway helper files.

## Validate the runtime on macOS

Check the target after startup with
`~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml status ubuntu`.

These scripts are available in the source checkout. The smoke runner
also needs the pinned Runtime sibling. Read
[smoke setup](../../smoke/README.md) first. Use a dedicated
test environment. The smoke runner builds the image and removes test
containers, including the default example container if it has the same
name. Run both scripts from the repository root on the Mac.

```bash
scripts/capture-apple-container-fixtures.sh
smoke/scripts/run-apple-container-smoke.sh
```

The fixture script captures the installed CLI's JSON output for review and
verifies read-only mount behavior, bind-conflict stderr, environment
inheritance, runtime exec behavior and fixed-target published-port reuse.
Its default output directory is `target/apple-container-fixtures/<UTC timestamp>/`,
with a sibling `.tar.gz` archive. A failed required check returns a nonzero
exit code.

The smoke runner builds and deploys the gateway and Linux arm64 helpers
to `~/aw-gateway-apple-smoke/runs/<UTC timestamp>/install` and runs the
live scenarios. Set `AWGATEWAY_INSTALL_ROOT` to override the install path.
The runner retains this install and the run evidence after completion.
