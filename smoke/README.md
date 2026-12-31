# AW Gateway smoke tests

Use the `smoke/` directory in the **source checkout** to test a disposable
host. `awsmoke deploy` builds and installs Gateway and refreshes the image.
Pytest exercises that installation separately. These live tests can stop
and remove containers, create keys and delete test workspaces. Keep them
off hosts with real users or data.

See the [scenario matrix](SCENARIOS.md) for coverage and the
[smoke guide](../docs/guides/smoke.md) for offline and live test options.

## Scope

The controller runs pytest and operates the selected hosts over SSH or
through local commands. The example inventory enables the first three
profiles. Adjust the aliases and paths before deployment.

| Inventory host | Transport | Runtime | Primary install |
| --- | --- | --- | --- |
| `ubuntu` | SSH alias `ubuntu` | Docker | `/opt/aw-gateway` |
| `rocky10` | SSH alias `rocky10` | rootless Podman | user-owned install |
| `macos-colima` | SSH alias `mac` | Colima/Docker | user-owned install |
| `macos-apple-container` | local process | Apple Container | configured user install |

## Access modes

On each host, the harness runs the installed Gateway and connects to
container SSH from that host. Linux SSH profiles also exercise a restricted
OpenSSH `ForceCommand` account. Colima and local transports skip those tests.

Each HTTP test starts `aw-gateway --config <temporary-config> http` on host
loopback. The controller connects through SSH local forwarding or directly
over loopback for local hosts. The test configs use predictable bearer
tokens. Never reuse these configs for a service.

## Source inputs

The build path requires Git, Python 3.11+, the repository toolchain and a
clean `../access-runtime` sibling beside `aw-gateway`, matching
[DEPENDENCIES.toml](../DEPENDENCIES.toml). Supply both full histories.
Unset `CARGO_TARGET_DIR`. The source check rejects missing metadata,
modified tracked files and untracked files outside the ignore rules.
The harness stages only committed files in two disposable Git repositories.
Local smoke inventory, virtual environments, other branches and previous
build outputs stay on the controller.

For Linux and Colima, the controller builds the Linux executables natively.
Use a Linux controller compatible with the guest architecture and libraries
and, for Linux hosts, with the host itself. The Colima build sends both
verified histories to the selected Mac to build the host executable. Use
only an authorized Mac with Git, Python 3.11+ and the Rust toolchain.
Check that `python3` resolves to Python 3.11 or newer in the non-interactive
SSH session used by the harness. Its search path can differ from the one
in an interactive shell.

The Apple Container build mounts the same source pair read-only on the
local Mac and places helper output in a separate mount. Each build host
verifies both checkouts and the Cargo graph before compiling with
`--locked`. The native and Linux helper builds use the same commits.
These builds and the optional `--skip-build` reuse path are smoke checks
only.

To test staging locally from the Gateway root without deploying anything,
run `python3 -I -B scripts/test-smoke-builds.py`. The fixtures exercise real
Git checkouts and the tar stream. They substitute local shells for the
remote and container hosts and record the requested Cargo commands.

## Harness commands

### Set up the controller

From the Gateway source root, create a virtual environment and a local
inventory. Keep your existing `inventory.toml` if you have one.

```bash
cd smoke
unset CARGO_TARGET_DIR
python3 -m venv .venv
.venv/bin/python -m pip install -e .
cp -n inventory.example.toml inventory.toml
```

Stay in `smoke/` for the following commands. Edit `inventory.toml` to set
SSH aliases, install paths and enabled hosts. Keep `repo_root = ".."`
under `[defaults]`. Hosts default to `transport = "ssh"`. Choose
`transport = "local"` to operate on the controller itself. Git ignores
the local inventory, virtual environment and generated configs.

### Deploy one host

This example uses the `ubuntu` Docker profile. First review the
[runtime setup](#runtime-setup). The SSH alias must work in batch mode
and support local forwarding. Install Git, Python 3 and the OpenSSH client
tools on the host. The operator needs access to Docker and passwordless
sudo for this profile.

```bash
.venv/bin/awsmoke hosts
.venv/bin/awsmoke check ubuntu
.venv/bin/python -m pytest tests/test_00_readiness.py --host ubuntu -q
```

Check the selected host and [installation paths](#what-gets-installed)
before continuing. Explicit deployment can target even a disabled inventory
entry. This command replaces files under the configured install root and
builds the image.

```bash
.venv/bin/awsmoke deploy ubuntu
```

For repeat runs, `--skip-build` reuses existing binaries and `--skip-image`
reuses the image. Omit both on first use.

### Prepare Linux restricted SSH tests

**Use a disposable account.** For the Linux SSH profiles, `setup-restricted`
creates or updates the configured user, changes groups (including `docker`
on Docker hosts) and replaces that user's `authorized_keys` with the
selected public key. It installs a host `sshd` Match snippet, validates
the configuration and reloads the daemon if the snippet changed. On Podman
it also enables lingering if `loginctl` is available and builds an image
for the restricted user.

Run after the Linux deployment. Choose a public key the controller can
use for batch SSH as `awsmoke@ubuntu`. The default without `--public-key`
is `~/.ssh/id_rsa.pub`.

```bash
.venv/bin/awsmoke setup-restricted ubuntu --public-key "$HOME/.ssh/id_ed25519.pub"
```

### Run the tests

Start with the prepared host.

```bash
.venv/bin/python -m pytest tests --host ubuntu -q
```

Repeat deployment for each selected profile. Skip restricted setup for
Colima and Apple Container. To run all enabled hosts after setup, omit
`--host ubuntu` and leave `AWSMOKE_HOSTS` and `AWSMOKE_HOST` unset. Deployments,
accounts and SSH configuration persist after the run.

## Transparent UDS Privileged Gate

`scripts/run-transparent-uds-stack-smoke.sh` is an opt-in,
Linux-only privileged integration test. It runs a Docker workload and
installs temporary `iptables` rules inside that container. It tests HTTP and
HTTPS redirects, original-destination recovery, AW Access Flow over exact
Unix socket mounts, ACL policy and MITM, parent proxy routing, fail-closed
proxy loss and Linux pinned-inode restart behavior. Use the
[host socket check](#host-socket-exposure-docker-gate) to exercise the
`aw-gateway` CLI and container lifecycle.

This gate and both TLS stack scripts require pristine sibling Git checkouts
of `aw-gateway`, `acl-proxy`, `access-runtime` and `agent-protocols`. The
caller supplies exact Gateway, Proxy and Runtime commit IDs and release
binaries built separately from those sources. Keep even ignored outputs
outside these checkouts. Each gate verifies both applications' manifest and
lock inventories, the common Runtime commit and tree and the Protocols pin
declared by Proxy. The checks use Python 3.11+ and Git. They do not compile
the binaries or prove that a supplied binary belongs to its claimed source.
Compare the reported hashes with the approved packages independently.

The UDS gate requires local Docker images `ubuntu:24.04` and
`python:3.12-slim` by default. Image preparation needs access to Ubuntu
package repositories. The temporary directory defaults to `$HOME`. To
change it, set `AW_UDS_STACK_SMOKE_TEMP_BASE` to an absolute directory.
The directory and its parents must be owned by root or the current user
and deny group and other writes.

Run the UDS gate once for each relay consumer. Set `ACL_SHA`, `RUNTIME_SHA`
and `GATEWAY_SHA` to the full approved commit IDs and replace the example
paths. If you ran a deployment from this checkout, use a fresh checkout
for the gate to avoid including local state.

```bash
AW_REPO=/absolute/path/to/aw-gateway
ACL_REPO=/absolute/path/to/acl-proxy
ACCESS_RUNTIME_REPO=/absolute/path/to/access-runtime
BUILD_ROOT=/absolute/path/to/fresh-build-output

(
set -eu
for consumer in standalone-relay integrated-agent; do
  "$AW_REPO/smoke/scripts/run-transparent-uds-stack-smoke.sh" \
    --relay-consumer "$consumer" \
    --acl-proxy-bin "$BUILD_ROOT/acl/release/acl-proxy" \
    --relay-bin "$BUILD_ROOT/acl/release/acl-proxy-access-flow-relay" \
    --agent-bin "$BUILD_ROOT/aw/release/aw-container-agent" \
    --acl-repo "$ACL_REPO" \
    --access-runtime-repo "$ACCESS_RUNTIME_REPO" \
    --aw-repo "$AW_REPO" \
    --expected-acl-sha "$ACL_SHA" \
    --expected-access-runtime-sha "$RUNTIME_SHA" \
    --expected-aw-sha "$GATEWAY_SHA"
done
)
```

Each run builds a disposable workload image and sends the bearer through
a one-use FIFO to keep it out of Docker launch metadata. It checks principal
and group authorization, protected header removal, token rotation,
retirement of old resolver generations and removal of credentials from
Docker metadata and the launcher environment. Linux can retain the initial
exec environment for trusted container root. The test assumes both container
root and the runtime operator are trusted.

The script reports repository, binary and image fingerprints. By default
it removes its containers, network, image and temporary files. Setting
`AW_UDS_STACK_SMOKE_KEEP_FAILED=1` skips cleanup on failure and can leave
processes and private test material behind.

The HTTP/1 check tests incremental delivery and interruption of an active
stream. See the ACL Proxy, Runtime and relay tests for HTTP/2, WebSocket,
backpressure limits and half-close behavior. The Rust asset tests
(`cargo test --locked --test assets`) check the script's
structural contract and shell syntax. They do not run this privileged gate.

The Docker workload sets `nofile=4096` to cover the integrated agent's
descriptor budget. It includes the agent reserve without an SSH bridge,
relay listeners, transient descriptors at accept time, source streams and
Unix channels. Set the process limit separately on Apple Container. The
agent checks the effective soft limit at startup and refuses to start if
the configured capacity exceeds it.

## Host Socket Exposure Docker Gate

`scripts/run-host-socket-exposure-smoke.sh` tests `host_socket_exposures`
with a temporary Unix socket echo server. It runs `aw-gateway up` on a
runtime-exec target, checks the persisted manifest and Docker bind, then
uses `aw-gateway run` to exchange bytes through the mounted socket. It
replaces the host listener inode, verifies that Gateway requires recreation,
removes and recreates the container and repeats the exchange. For relay and
proxy coverage, see the [privileged UDS gate](#transparent-uds-privileged-gate).

The gate requires Linux and a local Unix-socket Docker endpoint and refuses
implicit image pulls. The default command builds the debug Gateway from
source and requires the local image `python:3.12-slim`. The second form
selects an existing executable by absolute path and an image. Run one form
from the repository root.

```bash
smoke/scripts/run-host-socket-exposure-smoke.sh

AW_HOST_SOCKET_SMOKE_GATEWAY_BIN=/absolute/path/to/aw-gateway \
AW_HOST_SOCKET_SMOKE_IMAGE=python:3.12-slim \
  smoke/scripts/run-host-socket-exposure-smoke.sh
```

Temporary containers, state, workspace, and socket files are removed on every
normal or failed run. Set `AW_HOST_SOCKET_SMOKE_KEEP_FAILED=1` to retain the
temporary directory after a failure. The script still removes the container.

## What gets installed

The Linux operator installation includes these files.

```text
<install-root>/
  bin/aw-gateway
  etc/gateway.toml
  etc/gateway-local.toml
  etc/gateway-runtime-exec.toml
  etc/gateway-http-limited.toml
  runtime/linux/
    aw-container-agent
    aw-container-bootstrap
    aw-ssh-command-filter
    sshd_config_agent
    start-container-sshd
```

Restricted Linux users use separate home installs under
`/home/awsmoke/aw-gateway` so their ephemeral test configs do not overwrite the
operator config.

For Colima, the harness derives the home directory from `install_root` and
expects the runtime CLIs under that user's `.local/bin`.

```text
<home>/.local/bin/colima
<home>/.local/bin/limactl
<home>/.local/bin/docker
```

Use a user-owned `install_root` under `/Users/<user>/` for this profile.

`smoke/scripts/run-apple-container-smoke.sh` generates a local-transport
inventory on the Mac, builds the native macOS `aw-gateway` and Linux arm64
container helpers, and installs them under
`~/aw-gateway-apple-smoke/runs/<UTC timestamp>/install` by default. It builds
the Apple Container Ubuntu image and runs pytest against the generated host
entry. Set `AWGATEWAY_INSTALL_ROOT` to override the per-run install path. The
runner retains the install and run evidence after completion. Deploying a
manually enabled Apple inventory entry with `awsmoke deploy` instead uses that
entry's configured `install_root`.
For repeated runs, the runner accepts `--skip-build` to reuse existing `target/release` and
`target/apple-linux-arm64` artifacts in the current checkout, and `--skip-image`
to reuse an already-built Apple Container image.

## Runtime setup

The example Docker profile uses `/opt/aw-gateway` and sudo for installation.

Rootless Podman on SELinux may be unable to relabel root-owned
`/opt/aw-gateway` bind mounts. Use a user-owned install for the operator and a
separate home install for the restricted user. Runtime helper sources
come from that host install, but their in-container mount targets remain under
`/opt/aw-gateway` so helper mountpoints do not land inside the workspace
mounted at the session home.

Start the Colima profile named `aw-gateway` before deployment. The Docker
socket is under the home directory derived from `install_root`.

```text
unix://<home>/.colima/aw-gateway/docker.sock
```

The rendered config uses an absolute Docker CLI path and a short control
socket directory. This example assumes `install_root = "/Users/example/aw-gateway"`.

```toml
[runtime]
program = "/Users/example/.local/bin/docker"

[target_defaults.control_sockets]
host_dir = "/Users/example/.cache/aw-gateway/sockets/{runtime_id}"
```

`macos-apple-container` requires Apple silicon macOS with Apple Container
installed and `container system start` already completed. It runs through
`transport = "local"` because the smoke harness is expected to execute on the
Mac itself, either directly or through local automation.

## Coverage

See [the live test matrix](SCENARIOS.md) for expected behavior, runtime
exceptions and coverage limits.
