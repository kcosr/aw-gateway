# Docker on Linux

[AW Gateway](../../README.md) · [Documentation](../README.md) ·
[Build and deployment](../deployment.md) · [SSH and local access](../ssh.md)

Choose one profile for the `ubuntu` target.

| Profile | Use it for |
| --- | --- |
| [Runtime exec](../../examples/docker/gateway-runtime-exec.toml) | A local shell or command through `docker exec`, without SSH |
| [Local SSH](../../examples/docker/gateway-local.toml) | SSH, SCP, SFTP or VS Code through a loopback listener |
| [Remote SSH](../../examples/docker/gateway-remote.toml) | Container SSH through a Linux host running OpenSSH |

For transparent proxy deployments, see the separate [Gateway TLS profile](../../examples/docker/gateway-access-flow-tls.toml),
[agent TLS example](../../examples/docker/container-agent-access-flow-tls.toml)
and [opaque TCP configuration](firewall.md#opaque-tcp-and-nonstandard-http-ports).
Read the [relay requirements](../access-flow.md) before enabling them.

Install the Docker CLI and start the daemon. The examples use
`unix:///var/run/docker.sock`. Check that the Gateway account can run
`docker info` against that daemon. Use the [Colima guide](colima.md) for
Docker in a macOS VM.

[Build Gateway](../../README.md#build) and work from the checkout root.
Set the binary directory in the same shell as the commands below.

```bash
BIN_DIR="$PWD/target/release"
```

For a [deployment package](../../README.md#deployment-packages), work
from the package root and set `BIN_DIR="$PWD/bin"` instead. The SSH steps
assume compatible host and container architectures and libraries.

The examples mount `~/workspace` from the Gateway account's home. Choose a
dedicated path in `target_defaults.workspace.path` if that location already
contains data. The profiles share a fixed container name. Before switching,
save any files you need from the container, end active sessions and use
`remove ubuntu` with the old config. This discards the container's writable
layer and keeps the mounted workspace.

## Build the image

Build the [Ubuntu image](../../examples/docker/Containerfile.ubuntu) as the
account that runs Gateway.

```bash
docker build \
  -t aw-gateway/ubuntu-base:latest \
  -f examples/docker/Containerfile.ubuntu \
  examples/docker
```

## Run without SSH

The runtime-exec example uses root in the container. With a rootful
Docker daemon and no user namespace remapping, new files in `~/workspace`
will belong to root on the host.

Only the host binary and image are needed.
With `BIN_DIR` set as above, validate the example, check the identity
and open a shell. After leaving the shell, stop the fixed container.

```bash
config=examples/docker/gateway-runtime-exec.toml
"$BIN_DIR/aw-gateway" --config "$config" config validate
"$BIN_DIR/aw-gateway" --config "$config" run ubuntu -- id
"$BIN_DIR/aw-gateway" --config "$config" shell ubuntu
"$BIN_DIR/aw-gateway" --config "$config" stop ubuntu
```

## Prepare an owner target

A local controller can run a worker alongside interactive terminals using
the [Docker owner example](../../examples/docker/gateway-owner.toml).
Set `runtime.docker_host` to the native Linux daemon's Unix socket. The
daemon must run as root without user namespace remapping. Gateway verifies
the agent's host PID against Docker, so a remote daemon, Docker Desktop
or Colima cannot provide this mode. Keep a separate workspace root for
each engine. Use an account trusted to administer the daemon.

Build the Ubuntu base above, then add a non-root worker matching the host
account and the Linux agent from the same Gateway build. Use an unused
UID in the image and a private writable `/run/user/<uid>` on the host.

```bash
(
  set -eu
  context=$(mktemp -d)
  trap 'rm -rf "$context"' EXIT
  cp "$BIN_DIR/aw-container-agent" "$context/"
  docker build --build-arg WORKER_UID="$(id -u)" --build-arg WORKER_GID="$(id -g)" \
    -t aw-gateway/sandbox:latest -f - "$context" <<'EOF'
FROM aw-gateway/ubuntu-base:latest
ARG WORKER_UID
ARG WORKER_GID
RUN groupadd -f -g "$WORKER_GID" worker && \
    useradd -M -u "$WORKER_UID" -g "$WORKER_GID" -d /work -s /bin/bash worker
COPY aw-container-agent /usr/local/bin/
EOF
)
config=examples/docker/gateway-owner.toml
"$BIN_DIR/aw-gateway" --config "$config" config validate
"$BIN_DIR/aw-gateway" --config "$config" targets --json
```

The example deletes its workspace when the session ends. The
[owner protocol](../owner.md) describes the controller handshake,
`owner_pty_slots`, shutdown and recovery.

## Prepare for SSH

Both SSH profiles use the container bootstrap to set up the session
identity. The agent supervises `sshd` and exposes its loopback endpoint
through a Unix socket. Install the OpenSSH tools including `ssh-keygen`
on the Gateway host. The client needs an SSH key pair. The examples use
`~/.ssh/id_ed25519` on the workstation.

The default socket path needs a writable `/run/user/<uid>`. If the host
doesn't provide it, set `target_defaults.control_sockets.host_dir` to a short,
private absolute path ending in `/{runtime_id}`.

Docker does not automatically map the host user into the container. The
Ubuntu image removes the stock `ubuntu` account to free UID and GID 1000.
Bootstrap runs as root and creates the session user from the authenticated
host account, with the same numeric UID and GID.

### Host layout

The local SSH example uses this layout.

```text
/opt/aw-gateway/
  bin/aw-gateway
  etc/gateway.toml
  runtime/linux/
    aw-container-agent
    aw-container-bootstrap
    aw-ssh-command-filter
    sshd_config_agent
    start-container-sshd
```

For SSH access, install the host executable and Linux helpers.

```bash
sudo install -d -m 0755 /opt/aw-gateway/bin /opt/aw-gateway/runtime/linux
sudo install -m 0755 "$BIN_DIR/aw-gateway" \
  /opt/aw-gateway/bin/aw-gateway
sudo install -m 0755 "$BIN_DIR/aw-container-agent" \
  /opt/aw-gateway/runtime/linux/aw-container-agent
sudo install -m 0755 "$BIN_DIR/aw-container-bootstrap" \
  /opt/aw-gateway/runtime/linux/aw-container-bootstrap
sudo install -m 0755 "$BIN_DIR/aw-ssh-command-filter" \
  /opt/aw-gateway/runtime/linux/aw-ssh-command-filter
sudo install -m 0755 examples/docker/start-container-sshd \
  /opt/aw-gateway/runtime/linux/start-container-sshd
sudo install -m 0644 examples/docker/sshd_config_agent \
  /opt/aw-gateway/runtime/linux/sshd_config_agent
```

`/opt/aw-gateway` is the recommended production layout. For local evaluation
without sudo, use the same relative layout under a user-owned directory and pass
an explicit `--config` path whose runtime mounts point at that directory.

The [startup helper](../../examples/docker/start-container-sshd) renders
[the base SSH configuration](../../examples/docker/sshd_config_agent)
with the managed authorized keys path, session environment and transfer
policy. It checks the result with `sshd -t` before starting `sshd`.

## Local Docker workstation

Install and validate the local config, then start the listener.

```bash
sudo install -d -m 0755 /opt/aw-gateway/etc
sudo install -m 0644 examples/docker/gateway-local.toml \
  /opt/aw-gateway/etc/gateway.toml
/opt/aw-gateway/bin/aw-gateway --config /opt/aw-gateway/etc/gateway.toml config validate
/opt/aw-gateway/bin/aw-gateway --config /opt/aw-gateway/etc/gateway.toml up ubuntu --json
```

Leave `up` running. Its JSON includes the `local_ssh` loopback endpoint
and the `client_config` path. In another terminal, register your workstation
public key. Save a copy of the current listener config in your own SSH
directory with an unused filename. The generated config disables host
key checking for the container. Review it before connecting and refresh
it when the listener port changes.

```bash
gateway=/opt/aw-gateway/bin/aw-gateway
config=/opt/aw-gateway/etc/gateway.toml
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

## Remote Docker host over SSH

On the Gateway host, install the remote config. Replace `dev.example.com`
in `client_config.host` with a hostname or SSH alias that the workstation
can reach. Keep `client_config.gateway_path` in sync with the host binary.

```bash
sudo install -d -m 0755 /etc/aw-gateway
sudo install -m 0644 examples/docker/gateway-remote.toml /etc/aw-gateway/gateway.toml
sudoedit /etc/aw-gateway/gateway.toml
/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml config validate
/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml targets
```

For accounts with a normal host shell, verify that
`/opt/aw-gateway/bin/aw-gateway config paths` selects the intended file
under that account. The generated `ProxyCommand` runs
`aw-gateway connect ubuntu` without `--config`.

To route matching users through Gateway on login, adapt the
[optional SSHD match block](../../examples/docker/sshd-match-restricted.conf)
to your group and paths. It uses `ForceCommand` with the explicit system
config. Have an administrator check the host configuration with `sshd -t`
before reloading SSHD.

On the workstation, [enroll the public key and generate the SSH alias](../ssh.md#connect-through-a-managed-host)
using the instructions for the account type. Use `aw-ubuntu` for container
SSH, SCP, SFTP or VS Code.

## Troubleshooting

- If startup fails, check `docker ps -a`, `docker logs <container>` and
  the Gateway logs in `~/workspace/.aw-gateway/logs/gateway` for the SSH examples.
- To check effective SSH policy, run `/usr/sbin/sshd -T -f /run/sshd_config_agent`
  inside the container as root. Check `.aw-gateway/ssh/authorized_keys`
  under the session user's home.
- If a remote alias reaches the host shell, check which `ProxyCommand`
  the workstation selected with `ssh -G aw-ubuntu`.

See [firewall policy](firewall.md) and [proxy and CA policy](proxy.md) for
optional network controls.
The [remote Access Flow example](../../examples/docker/gateway-access-flow-tls.toml)
requires separate [TLS and firewall setup](firewall.md#remote-access-flow-tlstcp).
