# Podman on Linux

[AW Gateway](../../README.md) · [Documentation](../README.md) ·
[Build and deployment](../deployment.md) · [SSH and local access](../ssh.md)

Choose one profile for the `ubuntu` target.

| Profile | Use it for |
| --- | --- |
| [Runtime exec](../../examples/podman/gateway-runtime-exec.toml) | A local shell or command through `podman exec`, without SSH |
| [Local SSH](../../examples/podman/gateway-local.toml) | SSH, SCP, SFTP or VS Code through a loopback listener |
| [Remote SSH](../../examples/podman/gateway-remote.toml) | Container SSH through a Linux host running OpenSSH |

Install Podman on `PATH` with support for `--userns=keep-id` and
`--passwd-entry`. For rootless Podman, check `podman info` under the
account that will run Gateway. Each user needs access to the image
in their own runtime. For a smaller first run, try the
[Podman quickstart](../../README.md#run-a-command-in-a-workspace).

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

Build the [Ubuntu image](../../examples/podman/Containerfile.ubuntu) as the
account that runs Gateway.

```bash
podman build \
  -t aw-gateway/ubuntu-base:latest \
  -f examples/podman/Containerfile.ubuntu \
  examples/podman
```

## Check resource limits

When using [CPU or memory limits](../resources.md#container-resource-limits)
with rootless Podman, use a cgroup v2 session with the requested controllers
delegated to the Podman user. A failed start can leave a stopped container
without a live cgroup path. Test delegation under the same account with
the image built above, even if Gateway rolled back the start.

```bash
podman run --rm --pull=never --network=none --userns=keep-id \
  --cpu-period 100000 --cpu-quota 100100 --memory 512m \
  localhost/aw-gateway/ubuntu-base:latest \
  cat /sys/fs/cgroup/cpu.max /sys/fs/cgroup/memory.max
```

For these limits of 1.001 CPUs and 512 MiB, expect `100100 100000` and
`536870912`. A guest can report `0::/` in `/proc/self/cgroup` even when
both limits are applied.

For a running container, set `name` to its Podman name or ID. The second
command assumes a private cgroup v2 namespace and an image with `cat`.

```bash
podman inspect --format '{{.HostConfig.CgroupManager}} {{.State.CgroupPath}}' "$name"
podman exec "$name" cat /sys/fs/cgroup/cpu.max /sys/fs/cgroup/memory.max
```

If a running container shares its caller's cgroup, save its files with
`podman cp` before removing it. Correct the host's delegation or run
from a delegated systemd user session, then start a fresh instance.
[Check the limits](../resources.md#check-limits-and-recover-files) before
resuming work.

## Run without SSH

The runtime-exec example uses root in the container. With rootless
Podman and Gateway's `--userns=keep-id`, container root maps to a
subordinate UID on the host. It may be unable to write to `~/workspace`.
Files it creates can require `podman unshare` to inspect or clean up.
To work as your own user, follow the
[quickstart](../../README.md#run-a-command-in-a-workspace).

Only the host binary and image are needed.
With `BIN_DIR` set as above, validate the example, check the identity
and open a shell. After leaving the shell, stop the fixed container.

```bash
config=examples/podman/gateway-runtime-exec.toml
"$BIN_DIR/aw-gateway" --config "$config" config validate
"$BIN_DIR/aw-gateway" --config "$config" run ubuntu -- id
"$BIN_DIR/aw-gateway" --config "$config" shell ubuntu
"$BIN_DIR/aw-gateway" --config "$config" stop ubuntu
```

## Prepare an owner target

A local controller can use a separate [owner target](../../examples/podman/gateway-owner.toml)
for a worker and concurrent terminals. The default is four terminals.
Set [`owner_pty_slots`](../owner.md#configure-the-target) to change the
limit or use zero to disable terminals. The worker has a separate slot.

Build the Ubuntu image above. Add the matching Linux guest binary from the same build as the
host Gateway, then validate the sample.

```bash
(
  set -eu
  context=$(mktemp -d)
  trap 'rm -rf "$context"' EXIT
  cp "$BIN_DIR/aw-container-agent" "$context/"
  podman build -t localhost/sandbox -f - "$context" <<'EOF'
FROM localhost/aw-gateway/ubuntu-base:latest
COPY aw-container-agent /usr/local/bin/
EOF
)
config=examples/podman/gateway-owner.toml
"$BIN_DIR/aw-gateway" --config "$config" config validate
"$BIN_DIR/aw-gateway" --config "$config" targets --json
```

Run the controller under a non-root account with a writable
`/run/user/<uid>` or choose a short private `control_sockets.host_dir`.
The sample deletes its workspace after the session. Review the
[owner protocol](../owner.md) for controller setup, profile verification
and interrupted cleanup.

## Prepare for SSH

Both SSH profiles use the container bootstrap to set up the session
identity. The agent supervises `sshd` and exposes its loopback endpoint
through a Unix socket. Install the OpenSSH tools including `ssh-keygen`
on the Gateway host. The client needs an SSH key pair. The examples use
`~/.ssh/id_ed25519` on the workstation.

The default socket path needs a writable `/run/user/<uid>`. If the host
doesn't provide it, set `target_defaults.control_sockets.host_dir` to a short,
private absolute path ending in `/{runtime_id}`.

### Host layout

The local SSH example uses this layout.

```text
/opt/aw-gateway/
  bin/
    aw-gateway
  etc/
    gateway.toml
  runtime/
    linux/
      aw-container-agent
      aw-container-bootstrap
      aw-ssh-command-filter
      sshd_config_agent
      start-container-sshd
```

For rootless Podman on SELinux hosts, a user-owned deployment root can be more
reliable than a root-owned `/opt/aw-gateway` tree. Podman may need to relabel
bind-mounted runtime files for the container, and rootless Podman cannot
relabel root-owned files in `/opt`. In that case, install the same layout under
a private user path such as `$HOME/aw-gateway` for local use. Update
the host-side source paths and executable paths. Keep the in-container
mount destinations and commands unchanged.

Install the host executable.

```bash
sudo install -d -m 0755 /opt/aw-gateway/bin
sudo install -m 0755 "$BIN_DIR/aw-gateway" /opt/aw-gateway/bin/aw-gateway
```

For SSH access, also install the Linux helpers and SSH files.

```bash
sudo install -d -m 0755 /opt/aw-gateway/runtime/linux
sudo install -m 0755 "$BIN_DIR/aw-container-agent" \
  /opt/aw-gateway/runtime/linux/aw-container-agent
sudo install -m 0755 "$BIN_DIR/aw-container-bootstrap" \
  /opt/aw-gateway/runtime/linux/aw-container-bootstrap
sudo install -m 0755 "$BIN_DIR/aw-ssh-command-filter" \
  /opt/aw-gateway/runtime/linux/aw-ssh-command-filter
sudo install -m 0755 examples/podman/start-container-sshd \
  /opt/aw-gateway/runtime/linux/start-container-sshd
sudo install -m 0644 examples/podman/sshd_config_agent \
  /opt/aw-gateway/runtime/linux/sshd_config_agent
```

The [startup helper](../../examples/podman/start-container-sshd) renders
[the base SSH configuration](../../examples/podman/sshd_config_agent)
with the managed authorized keys path, session environment and transfer
policy. It checks the result with `sshd -t` before starting `sshd`.

## Local Podman workstation

Install and validate the local config, then start the listener.

```bash
sudo install -d -m 0755 /opt/aw-gateway/etc
sudo install -m 0644 examples/podman/gateway-local.toml \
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

## Remote Podman host over SSH

On the Gateway host, install the remote config. Replace `dev.example.com`
in `client_config.host` with a hostname or SSH alias that the workstation
can reach. Keep `client_config.gateway_path` in sync with the host binary.

```bash
sudo install -d -m 0755 /etc/aw-gateway
sudo install -m 0644 examples/podman/gateway-remote.toml /etc/aw-gateway/gateway.toml
sudoedit /etc/aw-gateway/gateway.toml
/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml config validate
/opt/aw-gateway/bin/aw-gateway --config /etc/aw-gateway/gateway.toml targets
```

For accounts with a normal host shell, verify that
`/opt/aw-gateway/bin/aw-gateway config paths` selects the intended file
under that account. The generated `ProxyCommand` runs
`aw-gateway connect ubuntu` without `--config`.

To route matching users through Gateway on login, adapt the
[optional SSHD match block](../../examples/podman/sshd-match-restricted.conf)
to your group and paths. It uses `ForceCommand` with the explicit system
config. Have an administrator check the host configuration with `sshd -t`
before reloading SSHD.

On the workstation, [enroll the public key and generate the SSH alias](../ssh.md#connect-through-a-managed-host)
using the instructions for the account type. Use `aw-ubuntu` for container
SSH, SCP, SFTP or VS Code.

## Troubleshooting

- If startup fails, check `podman ps -a`, `podman logs <container>` and
  the Gateway logs in `~/workspace/.aw-gateway/logs/gateway` for the SSH examples.
- To check effective SSH policy, run `/usr/sbin/sshd -T -f /run/sshd_config_agent`
  inside the container as root. Check `.aw-gateway/ssh/authorized_keys`
  under the session user's home.
- If a remote alias reaches the host shell, check which `ProxyCommand`
  the workstation selected with `ssh -G aw-ubuntu`.

See [firewall policy](firewall.md) and [proxy and CA policy](proxy.md) for
optional network controls.
