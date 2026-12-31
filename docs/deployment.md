# Build and deployment

[AW Gateway](../README.md) · [Documentation](README.md)

## Choose a build

For a release, select an annotated `v<version>` Git tag and read
[the changelog](../CHANGELOG.md) at that tag. Match Gateway and its pinned
Runtime on each build host.

- [Runtime exec](ssh.md#local-workstation-mode) with the agent disabled
  needs only the host Gateway and a compatible container image.
- For SSH deployments follow the [runtime guide](README.md#deploy-a-workspace).
  Build `aw-gateway` for the host and the three helpers for Linux. A single
  Linux build works if CPU and system libraries match. For example, on an
  arm64 Mac with an arm64 Linux VM, build separately on macOS and Linux.
- [Modal](guides/modal.md) needs the controller and a matching Python helper.
  Use the [Modal package](#deployment-packages) or a standalone helper.
  The VM uses your own prebuilt image.

## Build

Start in an empty parent directory. Use Git to clone
[Gateway](https://github.com/kcosr/aw-gateway) and
[Access Runtime](https://github.com/kcosr/access-runtime). Install Bash, Python
3.11 or later, rustup and a C toolchain with a linker. The commands below
use the default Gateway branch. To build a release, select its tag before
reading the pin. If you already have Gateway, start with the Runtime clone.

```bash
git clone https://github.com/kcosr/aw-gateway.git aw-gateway
git clone https://github.com/kcosr/access-runtime.git access-runtime
cd aw-gateway
pin=$(python3 -c 'import tomllib; print(tomllib.load(open("DEPENDENCIES.toml", "rb"))["dependencies"]["access-runtime"]["commit"])')
git -C ../access-runtime checkout --detach "$pin"
```

Keep these sibling names. Cargo resolves local paths into `../access-runtime`.
[DEPENDENCIES.toml](../DEPENDENCIES.toml) fixes both its Git commit and
root tree. `Cargo.lock` fixes registry versions. Allow registry access or
prepare a complete cache.

Run commands from `aw-gateway/`. The checked-in `rust-toolchain.toml` selects Rust 1.99.1 with rustfmt
and Clippy. For a verified build, start with clean sources before generating
any outputs, including ignored files such as `target/`. Leave
`CARGO_TARGET_DIR` unset and use a Cargo home without configuration overrides.

```bash
# Inspect the declared pin and local manifest and lock without a Runtime checkout.
python3 -I -B scripts/release-tools/verify.py --product aw-gateway --schema-only

# Verify both Git identities and the resolved dependency graph, then build all four programs.
scripts/check-access-runtime-pin.sh
```

The verifier checks every Runtime path and exact package version, the Linux
test crates, transitive Windows trust package and the relay's test-only
`test-support` feature. Gateway permits no patch or replacement tables.
The verifier accepts linked Git worktrees. For an offline check with
independent Git directories and cached registry dependencies, run the
following command before building.

```bash
python3 -I -B scripts/release-tools/verify.py --product aw-gateway --independent --offline
```

For development with local edits, `cargo build --locked --release --bins`
skips the source checks.

Both build paths produce these files.

```text
target/release/aw-gateway
target/release/aw-container-bootstrap
target/release/aw-container-agent
target/release/aw-ssh-command-filter
```

Install `aw-gateway` on the host. For targets that use the Linux helpers,
install them in the image or mount them read-only as shown in the guides.

## Deployment packages

For a native distribution, use the package builder **instead of running
the build above**. It invokes the same verified build. Start from a clean,
output-free Gateway checkout and its [pinned Runtime sibling](../DEPENDENCIES.toml). Run **one** of these
commands before any other Cargo command. Choose a new output directory
outside both checkouts, with an existing trusted parent.

```bash
# Standard package, no Python runtime or Modal SDK
python3 -IB scripts/package.py "$HOME/aw-gateway-standard"

# Modal package, with a private Python runtime, SDK and helper
python3.14 -IB scripts/package.py "$HOME/aw-gateway-modal" --modal-runtime "$archive"
```

For the second command, first [download the matching runtime archive](../modal-helper/README.md#build-a-modal-package).
The builder verifies the source pair, builds all four release binaries,
copies assets, examples, sample configurations, guides and license notices,
and writes `BUILD-INFO.json` and `SHA256SUMS`. It moves the package and
checks it offline before publishing the directory. Recheck the installed
files with `(cd "$PACKAGE" && shasum -a 256 -c SHA256SUMS)`.

Install the entire directory under a trusted prefix. Put its `bin` on
`PATH` or symlink `bin/aw-gateway` into a directory on `PATH`. Keep
the matching `lib/aw-gateway/modal` beside `bin` on Modal controllers.
Only use the Linux container helpers for the guest's architecture, even
when the controller runs on macOS.

For [Modal](guides/modal.md), omit `[modal].helper` to use the
bundled runtime. An explicit absolute path selects a separately installed
helper and takes precedence. Keep your private profile and configuration
outside the package. Neither variant needs system Python at runtime for
the bundled functionality.

## Binaries and container layout

This repository builds four binaries:

- `aw-gateway`: host-side CLI, SSH dispatcher, optional HTTP API daemon,
  runtime lifecycle manager, and client-config generator.
- `aw-container-bootstrap`: optional in-container bootstrap entrypoint that
  prepares identity/state and then execs the agent.
- `aw-container-agent`: container-side supervisor, control socket, service
  manager, idle-cleanup agent, and SSH socket bridge.
- `aw-ssh-command-filter`: container-side SSHD `ForceCommand` helper used to
  check SFTP and legacy SCP requests under the configured [transfer policy](ssh.md#transfer-policy-and-dispatch-permissions).

This diagram shows an SSH deployment with the optional HTTP listener.

```mermaid
flowchart LR
    subgraph workstation["Workstation"]
        client["SSH / SCP / SFTP / VS Code or HTTP client"]
    end

    subgraph host["Managed host or local workstation"]
        hostssh["Host sshd (managed deployments)"]
        gw["aw-gateway: CLI, SSH dispatch, HTTP listener, client-config generation"]
        runtime["Podman / Docker / Colima / Apple container"]
        wsdir["Host workspace and state directory"]
    end

    subgraph container["Managed container"]
        boot["aw-container-bootstrap (optional entrypoint)"]
        agent["aw-container-agent: service supervisor, control socket, SSH bridge"]
        sshd["container sshd and aw-ssh-command-filter"]
        svc["configured services"]
    end

    client -- "ssh user@host" --> hostssh
    hostssh -- "ForceCommand" --> gw
    client -- "local listener or HTTP" --> gw

    gw -- "exec / inspect / remove" --> runtime
    runtime -- "bind mounts: binaries, configs, workspace" --> container
    runtime -- "manages" --> wsdir

    gw -- "control socket" --> agent
    gw -- "SSH bridge" --> sshd

    boot -- "execs into" --> agent
    agent -- "supervises" --> sshd
    agent -- "supervises" --> svc
```

### Changing core limits

Deploy matching Gateway, bootstrap and agent binaries. Gateway puts the
[selected services](services.md#core-limits-for-development) in the
entrypoint arguments and records a digest of their names in a container
label. Names are visible in process metadata. Protect both guest files.
They still select the agent program and the command under each name.
Changing a command under the same name keeps its permission.

Adding, changing or removing a selection requires a fresh container.
Stop/start retains the old entrypoint and Gateway refuses reuse if the
selection differs. Restore the previous configuration to copy files out
first. Check [cleanup settings](lifecycle.md#workspace-cleanup-and-cancellation)
before stopping. Drain existing sessions and listeners, remove the old
instance, restart persistent Gateway processes with the new configuration
and create the replacement. For rollback, retire the opted-in processes
and remove both settings before deploying older binaries.

## Assets

Use the SSHD files from the example for your runtime. The [assets directory](../assets/)
also contains helpers for custom deployments.

- `assets/acl-proxy.example.toml`: starter `acl-proxy` allowlist for common
  coding-agent egress. Review and adapt before deploying.
- `assets/aw-access-flow-firewall`: sample host helper that applies, checks,
  and reports nftables rules limiting a rootless Podman container's egress to
  the proxy listeners of a named class. See
  [Access Flow Egress Helper](guides/firewall.md#access-flow-egress-helper).
- `assets/aw-iptables`: applies, checks, and reports namespace-local proxy
  firewall rules for a running container PID.
- `assets/aw-transparent-uds-firewall`: installs, validates, repairs, and
  watches the optional host-proxy profile's generation-based, fail-closed
  transparent firewall inside the container.
- `assets/ensure-storage-conf`: creates a rootless Podman storage config for
  shared image storage on managed hosts. It takes explicit `--template`,
  `--shared-store`, and optional `--storage-conf` arguments.
- `assets/copy-skel`: recursively copies regular files into a workspace
  without overwriting existing files. It takes explicit `--skel-dir` and
  `--workspace` arguments.
- `assets/copy-workspace-template`: copies a workspace template into an empty
  gateway-owned workspace path. It takes explicit `--template`, `--dest`, and
  optional repeated `--exclude` arguments.
- `assets/sshd_config_agent` uses `/usr/libexec/openssh/sftp-server`
  and binds to loopback. The Ubuntu examples use `/usr/lib/openssh/sftp-server`.
  The Colima and Apple variants listen on `0.0.0.0` inside the guest
  for published ports. Verify both the address and subsystem path
  before substituting an SSHD file.
- `assets/start-container-sshd`: prepares `/run/sshd`, generates missing SSH
  host keys, merges SSHD session environment into a runtime SSHD config,
  renders transfer policy, validates the result, and execs container `sshd`.
