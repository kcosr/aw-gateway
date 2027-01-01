# AW Gateway

AW Gateway starts and reuses container workspaces. Define a **target** in
TOML with an image, a workspace directory and a cleanup policy. Then run
a command from the host, open a shell, or connect to a container's SSH
server with OpenSSH, SCP, SFTP or VS Code. An optional HTTP API supports
automation and interactive terminals.

For [remote builds](docs/guides/peer-builds.md), enable the experimental
`peer` feature on both Gateways. Upload source, start a build on the server's
Podman host or an explicitly selected [Modal sandbox](docs/guides/peer-builds.md#build-on-modal)
and collect results later. The service holds the provider credentials.

Use Podman or Docker on Linux, Colima or Apple Container on macOS, or
the host CLI for [ephemeral builds on Modal](docs/guides/modal.md).
The runtime provides isolation. Review the host commands, mounts,
network access and credentials in a configuration before using it.

For a local controller that needs a warm workspace, configure an
[exclusive owner](docs/owner.md). Linux Podman and Docker support a worker
and independent terminals. A [Modal owner](docs/guides/modal.md#run-a-live-worker)
can run one worker at a time in an offline VM.

[Documentation](docs/README.md) · [Command line](docs/cli.md) ·
[Configuration](docs/configuration.md) · [Changelog](CHANGELOG.md)

## Build

If you already have a [deployment package](#deployment-packages), skip
to [your first workspace](#run-a-command-in-a-workspace).

For a source build you need Git, Python 3.11+,
Bash, a native C toolchain, rustup and access to locked Cargo dependencies.
The [build instructions](docs/deployment.md#build) show how to check out
`aw-gateway/` and its only sibling, `access-runtime/`, at the exact
[required revision](DEPENDENCIES.toml). Use the Rust 1.99.1 toolchain
selected by the checkout.

From the root of a fresh Gateway checkout, before generating any files,
verify the sources and build the four release binaries.

```bash
unset CARGO_TARGET_DIR
scripts/check-access-runtime-pin.sh
```

## Run a command in a workspace

Try the [Podman example](examples/podman/gateway-quickstart.toml) on Linux.
It runs commands directly through Podman, without SSH, an agent or a
listening port. Choose the binary for your layout and keep using the same shell.

| Working directory | Run once |
| --- | --- |
| Source checkout root after building | `gw=./target/release/aw-gateway` |
| Deployment package root | `gw=./bin/aw-gateway` |

First check the configuration. These two commands work without Podman.

```bash
cfg=examples/podman/gateway-quickstart.toml
"$gw" --config "$cfg" config validate
"$gw" --config "$cfg" targets --json
```

Expect `ok`, then a target named `demo` with `access` set to `runtime_exec`.
To continue, use rootless Podman with `--userns=keep-id` and `--passwd-entry`
support and access to the Ubuntu image. Confirm that the container name
`aw-gateway-demo` and path `~/.cache/aw-gateway/demo` are unused. Gateway creates the directory
and mounts it read-write at `/work`. The guest has networking disabled.

```bash
podman pull docker.io/library/ubuntu:26.04
"$gw" --config "$cfg" up demo --json
"$gw" --config "$cfg" run demo -- id
"$gw" --config "$cfg" run demo -- sh -c 'echo hello > /work/greeting'
cat "$HOME/.cache/aw-gateway/demo/greeting"
"$gw" --config "$cfg" status demo --json
```

The host should print `hello`. Status should report `container-running`.
An `agent_ready` value of `false` is expected for this target. The fixed
container stays up between commands. Save any files you need from the
container's writable layer, then stop and remove the container.

```bash
"$gw" --config "$cfg" stop demo
"$gw" --config "$cfg" remove demo
```

The host directory, including `greeting`, and the image remain.

## Choose a deployment

| Goal | Guide |
| --- | --- |
| Run locally or give users SSH access on Linux | [Podman](docs/guides/podman.md) or [Docker](docs/guides/docker.md) |
| Run on a Mac | [Colima](docs/guides/colima.md) or [Apple Container](docs/guides/apple-container.md) (experimental) |
| Upload sources, build in a VM and retrieve results | [Modal](docs/guides/modal.md) |
| Manage keys, listeners and transfers | [SSH and local access](docs/ssh.md) |
| Automate work | [Named launches](docs/launches.md), [file copy](docs/cli.md#copy-files-and-directories) and [HTTP API](docs/http-api.md) |
| Manage startup, services and recovery | [Lifecycle](docs/lifecycle.md) and [container agent](docs/services.md) |

### Deployment packages

[Build a native package](docs/deployment.md#deployment-packages) from
fresh sources. Choose the standard package or include the Modal helper
and its Python runtime. Keep the package together. SSH deployments need
Linux helpers matching the guest architecture, even on a macOS host.

### Guest networking

Containers use the engine's network settings by default. Modal defaults
to networking off. Set [`network_enabled`](docs/resources.md#guest-networking)
on the target or template before creation. Review host sockets and mounts
separately.

### Container resource limits

Set [CPU and memory limits](docs/resources.md#container-resource-limits)
or offer approved sizes through local `up --var`. Existing containers
retain their limits across restarts. Save files before recreating them.

## Contributing

See [development, tests and releases](docs/development.md) and the
[smoke test guide](docs/guides/smoke.md). AW Gateway uses the
[MIT license](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES).
