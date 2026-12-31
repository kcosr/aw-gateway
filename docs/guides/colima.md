# Colima on macOS

[AW Gateway](../../README.md) · [Documentation](../README.md) ·
[Build and deployment](../deployment.md) · [SSH and local access](../ssh.md)

> [!WARNING]
> Colima support has had lighter real-world testing than the Linux
> Podman and Docker paths. Treat this guide as a local-workstation starting
> point and validate the target profile, architecture, SSH path, and any site
> policy hooks before relying on it operationally.

Colima runs Docker inside a Linux VM. The SSH-backed example uses
`local_ssh.backend = "published_port"` and `readiness = "ssh_only"` so the
gateway connects to a loopback-published container SSH port. The no-SSH
runtime-exec example uses the Colima Docker socket and `docker exec` instead,
so it does not need a local SSH listener or a published container SSH port.

Choose [runtime exec](../../examples/colima/gateway-runtime-exec.toml) for
local shells and commands or [local SSH](../../examples/colima/gateway-local.toml)
for OpenSSH, SCP, SFTP and VS Code Remote SSH.

[Build Gateway](../../README.md#build) for macOS. The SSH profile also
needs the three Linux helpers for the VM architecture. Use the same Git
revision for both builds. Run these commands from the macOS checkout root.
For [deployment packages](../../README.md#deployment-packages), use the
macOS package root and substitute each package's `bin/` directory in the
install commands.

## Install Colima and the Docker CLI

Install both tools. For example, with Homebrew, run `brew install colima docker`.
Other options for Colima include MacPorts, Nix and Mise. Verify both
executables are on `PATH`.

```bash
colima version
docker --version
```

Non-interactive SSH sessions on macOS may not load the same shell startup files
as an interactive terminal. If Colima or Docker live under a user-local bin
directory such as `$HOME/.local/bin`, either make that path available to the
SSH session or set the Docker CLI explicitly in the `runtime` table of the chosen config.

```toml
[runtime]
type = "colima"
profile = "aw-gateway"
program = "/Users/example/.local/bin/docker"
```

## Start Colima

Use a dedicated profile and match the Linux helper architecture to the
VM. This example uses the default architecture. On Apple silicon a
native VM needs Linux arm64 helpers. An x86_64 VM needs Linux x86_64
helpers.

```bash
colima start --profile aw-gateway --runtime docker --cpu 2 --memory 4 --disk 20
export DOCKER_HOST="unix://$HOME/.colima/aw-gateway/docker.sock"
docker info
```

Both examples set `runtime.type = "colima"` and `runtime.profile = "aw-gateway"`.
Gateway derives the same Docker socket from that profile.

## Build the image and install Gateway

Build the [Ubuntu image](../../examples/colima/Containerfile.ubuntu) with
the profile selected above. Install the macOS executable under your home
directory.

```bash
docker build \
  -t aw-gateway/ubuntu-base:latest \
  -f examples/colima/Containerfile.ubuntu \
  examples/colima
HOST_BIN_DIR="$PWD/target/release"
install -d -m 0755 ~/aw-gateway/bin ~/aw-gateway/etc
install -m 0755 "$HOST_BIN_DIR/aw-gateway" ~/aw-gateway/bin/aw-gateway
```

The examples replace `/Users/example/aw-gateway` with `$HOME/aw-gateway`.
Use a dedicated directory and check the rendered paths. The local SSH
and runtime-exec examples share a fixed container name and workspace.
Before switching, save files you need from the container, close active
sessions and run `~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml remove ubuntu`
with the old config. This discards the container's writable layer and
retains the mounted workspace.

## Run without SSH

This example runs commands as root in the container and keeps the
container running until stopped. Files in the bind mount follow the
runtime's UID mapping.

```bash
sed "s#/Users/example/aw-gateway#$HOME/aw-gateway#g" \
  examples/colima/gateway-runtime-exec.toml > ~/aw-gateway/etc/gateway.toml
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml config validate
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml run ubuntu -- id
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml shell ubuntu
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml stop ubuntu
```

## Set up local SSH

For SSH, have OpenSSH tools including `ssh-keygen` and a workstation key
pair available. These commands assume `~/.ssh/id_ed25519`. The
[startup helper](../../examples/colima/start-container-sshd) combines
[the base SSH configuration](../../examples/colima/sshd_config_agent)
with the managed authorized keys path, session environment and transfer
policy, then checks the result with `sshd -t`. The guest listens on
`0.0.0.0:22` so the runtime can forward to it.

Set `LINUX_BIN_DIR` to the Linux build or package directory containing
the three helpers.

```bash
LINUX_BIN_DIR=/path/to/linux-arm64/target/release
install -d -m 0755 ~/aw-gateway/runtime/linux
install -m 0755 "$LINUX_BIN_DIR/aw-container-agent" \
  ~/aw-gateway/runtime/linux/aw-container-agent
install -m 0755 "$LINUX_BIN_DIR/aw-container-bootstrap" \
  ~/aw-gateway/runtime/linux/aw-container-bootstrap
install -m 0755 "$LINUX_BIN_DIR/aw-ssh-command-filter" \
  ~/aw-gateway/runtime/linux/aw-ssh-command-filter
install -m 0755 examples/colima/start-container-sshd \
  ~/aw-gateway/runtime/linux/start-container-sshd
install -m 0644 examples/colima/sshd_config_agent \
  ~/aw-gateway/runtime/linux/sshd_config_agent
```

Bootstrap runs as root and sets up the session user with the host username,
UID and GID. The Ubuntu image removes the stock `ubuntu` user to avoid a
common UID conflict. Bootstrap can reuse a numeric GID under another group
name. If a UID already belongs to another user or a name conflicts, adjust
the image or set explicit values under `targets.ubuntu.identity`. Check
access to the mounted workspace after any change.

The agent supervises SSHD with `control_socket = false` and its SSH
bridge disabled. The gateway uses the Docker-published loopback port for
SSH readiness. This profile needs no Unix socket across the macOS and
Linux VM boundary.

```text
SSH client -> Gateway loopback listener -> Docker loopback port -> container:22
```

The SSH example sets `CODEX_HOME` to `/var/lib/codex` for container-local
state. Its `targets.ubuntu.runtime.extra_run_args` add `SYS_ADMIN` and
disable seccomp and AppArmor confinement for tools that use Bubblewrap.
Review those settings before running this profile. Remove the extra
arguments when the workload does not need them.

### Start the listener

Generate the local configuration.

```bash
sed "s#/Users/example/aw-gateway#$HOME/aw-gateway#g" \
  examples/colima/gateway-local.toml > ~/aw-gateway/etc/gateway.toml
```

Review `~/aw-gateway/etc/gateway.toml`, especially the additional
runtime arguments above. Then validate the profile and start the target.

```bash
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

## Troubleshooting

On a new Colima profile the published port can take time to become
reachable. If SSH readiness times out, check the VM and container before
retrying.

```bash
colima status --profile aw-gateway
DOCKER_HOST="unix://$HOME/.colima/aw-gateway/docker.sock" docker ps -a
~/aw-gateway/bin/aw-gateway --config ~/aw-gateway/etc/gateway.toml status ubuntu
```

If you need to recreate the target, save your data first and follow the
removal steps above. Check helper architecture and session UID/GID if
ownership or startup looks wrong. See [firewall policy](firewall.md)
and [proxy and CA policy](proxy.md) for optional network controls.
