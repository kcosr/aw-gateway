# Test a deployment

[AW Gateway](../../README.md) · [Documentation](../README.md)

Choose a check based on what you need to verify. Use the Gateway source
checkout for these tests. Deployment packages include the guides but omit
the harness.

## Check build staging locally

From the Gateway source root, run the following command with Git and
Python 3.11 or newer.

```bash
python3 -I -B scripts/test-smoke-builds.py
```

This exercises Git staging, the macOS tar transfer and Apple Container
build mounts using synthetic sources and a stand-in for Cargo. It runs
without a runtime host, sibling checkout or deployment.

## Test Gateway on a disposable host

The live suite exercises Docker, rootless Podman, Colima and Apple Container.
It covers CLI commands, container SSH, file transfers, cleanup and HTTP over
loopback or an SSH tunnel. See the [scenario matrix](../../smoke/SCENARIOS.md)
for coverage by host.

1. Prepare the [pinned sources](../../README.md#build) and check the
   [build requirements](../../smoke/README.md#source-inputs). Colima builds
   transfer both Git histories to the selected Mac.
2. Check the [runtime setup](../../smoke/README.md#runtime-setup) and follow
   the [harness commands](../../smoke/README.md#harness-commands) to select
   and deploy one host. Deployment writes binaries and configuration,
   then builds an image. Linux restricted-user setup also replaces that
   account's `authorized_keys` and can reload the host SSH daemon.
3. Run pytest against the prepared host. Tests stop and remove containers.
   Use a dedicated test account and workspace.

## Test Linux networking

Two separate Docker checks cover [host socket replacement](../../smoke/README.md#host-socket-exposure-docker-gate)
and [privileged transparent proxy integration](../../smoke/README.md#transparent-uds-privileged-gate).
The latter also requires ACL Proxy, Agent Protocols and separately built
binaries. Neither runs as part of the Rust test suite.

The source checkout also includes `smoke/scripts/run-transparent-firewall-smoke.sh`
for a privileged firewall check and two TLS Access Flow tests in the same
directory. Review `run-tls-access-flow-stack-smoke.sh` for a local stack
or `run-tls-access-flow-cross-host-smoke.sh` for a second host over SSH.
Each TLS script lists its required inputs in `usage()`.
