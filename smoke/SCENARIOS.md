# AW Gateway smoke test scenarios

Follow the [smoke setup](README.md#harness-commands) in the source checkout
before running these tests. Pytest runs on the controller and uses the
configured SSH or local transport to exercise each prepared host. Test
paths below are relative to `smoke/`.

## Host And Access Matrix

These profiles come from `inventory.example.toml`. Set the aliases and
install paths for each host. Apple Container is disabled in that example and is
also supported through the dedicated Mac smoke runner.

| Inventory host | Transport | Runtime | Install layout | Covered access paths |
| --- | --- | --- | --- | --- |
| `ubuntu` | SSH alias `ubuntu` | Docker | `/opt/aw-gateway` | operator SSH, restricted SSH, host-local container SSH, HTTP API tunnel |
| `rocky10` | SSH alias `rocky10` | rootless Podman | user-owned install | operator SSH, restricted SSH, host-local container SSH, HTTP API tunnel |
| `macos-colima` | SSH alias `mac` | Colima/Docker | user-owned install | operator SSH, host-local container SSH, HTTP API tunnel |
| `macos-apple-container` | local process | Apple Container | configured user install | local gateway, host-local container SSH, loopback HTTP API |

Linux restricted access uses an `awsmoke` user in the `aw-gateway-users`
group. The separate [restricted setup](README.md#prepare-linux-restricted-ssh-tests)
configures host `sshd` to invoke `aw-gateway` through `ForceCommand`.

macOS coverage uses Colima over SSH or Apple Container through local execution
on the Mac. Restricted `ForceCommand` coverage requires an SSH transport and
is skipped for Colima.

## Readiness

Implemented in `tests/test_00_readiness.py`.

| Scenario | Hosts |
| --- | --- |
| SSH hosts accept non-interactive `BatchMode` connections and local hosts run commands directly | all enabled hosts |
| Passwordless `sudo -n true` works where the inventory marks sudo as required | `ubuntu`, `rocky10` and any other host with `requires_sudo = true` |
| Runtime CLI is available to the configured host user | all enabled hosts |
| `git` is available for host build and deployment tasks | all enabled hosts |

## Gateway Lifecycle

Implemented in `tests/test_10_lifecycle.py`.

| Scenario | Hosts |
| --- | --- |
| Deployed gateway config validates with `config validate` | all enabled hosts |
| `config paths --json` reports the deployed explicit config and checked paths | all enabled hosts |
| `config paths --json` selects a temporary user config when no explicit config is passed | all enabled hosts |
| A temporary root config uses `extends` to inherit the deployed config and add a launch | all enabled hosts |
| A temporary root config validates scoped `container_home` and service `user` templates | all enabled hosts |
| Gateway target listing succeeds and includes the smoke target | all enabled hosts |
| `run <target> -- id` starts or reuses the container and executes inside it | all enabled hosts |
| Status JSON reports the target after execution | all enabled hosts |
| Stop succeeds and leaves the target in a stopped or absent state | all enabled hosts |

## Session Environment And Streamed Stdin

Implemented in `tests/test_12_session_env_and_stdin.py`.

| Scenario | Hosts |
| --- | --- |
| `session_env_inherit` copies an allow-listed gateway process environment key into a session command | all enabled hosts |
| The inherited session environment key is absent from a later command when the gateway process does not provide it | all enabled hosts |
| `run` keeps piped stdin attached through the final container exec | all enabled hosts |
| `launch` keeps piped stdin attached through the final container exec | all enabled hosts |

## Host-Local Container SSH

Implemented in `tests/test_15_host_local_container_ssh.py`.

The controller invokes `aw-gateway` over the host transport. The host uses
a generated client bundle to connect to the container over SSH. Tests write
a temporary SSH config with an absolute path to the generated identity.

| Scenario | Hosts |
| --- | --- |
| Local gateway config validates | all enabled hosts |
| `add-container-key` installs the bundle's generated inner public key for container SSH | all enabled hosts |
| `client-bundle` generates a usable host-local SSH bundle | all enabled hosts |
| Host-local `ssh -F <ssh-config-file> aw-<target> id` executes inside the container | all enabled hosts |

## Direct Published-Port SSH

Implemented in `tests/test_16_direct_published_ssh.py`.

These tests derive a temporary config from the deployed host-local config,
switch the fixed target to `local_ssh.mode = "direct"` with
`backend = "published_port"`, and keep the direct target alive independently of
the gateway process by disabling inherited idle cleanup.

| Scenario | Hosts |
| --- | --- |
| Direct published-port config validates | all enabled hosts |
| `up --json` returns after the direct SSH endpoint is ready | all enabled hosts |
| Generated direct client bundle uses `HostName 127.0.0.1` and no `ProxyCommand` | all enabled hosts |
| Host-local `ssh -F <ssh-config-file> aw-<target>` connects directly to the published container SSH port | all enabled hosts |
| Running status reports matching `local_ssh` and live `ssh_tcp`; stopped status preserves `local_ssh` but omits `ssh_tcp` | all enabled hosts |

## Runtime exec

Implemented in `tests/test_18_runtime_exec.py` on all enabled hosts.

- Validate the runtime-exec configuration and exercise `run` and `shell`.
- Check the `runtime_exec` access label in status and look for the running
  instance in `status --all`. Apple Container may already report `not-running`.
- Verify that `client-config` rejects a target without SSH access.

## Container SSH Transfer Policy

Implemented in `tests/test_25_transfer_policy.py`.

These tests use the same host-local generated client bundle as the container
SSH smoke test. Each case rewrites a temporary host config with a specific
`[container_ssh.transfer]` policy, starts the target, and verifies upload and
download behavior for SFTP, default OpenSSH `scp`, and legacy `scp -O`.

| `sftp` | `legacy_scp` | Expected SFTP | Expected default `scp` | Expected legacy upload | Expected legacy download |
| --- | --- | --- | --- | --- | --- |
| `allow` | `allow` | allow | allow | allow | allow |
| `allow` | `deny` | allow | allow | deny | deny |
| `deny` | `allow` | deny | deny | allow | allow |
| `allow` | `inbound` | allow | allow | allow | deny |
| `allow` | `outbound` | allow | allow | deny | allow |
| `deny` | `deny` | deny | deny | deny | deny |

The default `scp` expectation assumes modern OpenSSH behavior, where default
`scp` uses the SFTP protocol. Legacy direction checks use `scp -O`: upload into
the container maps to `legacy_scp = "inbound"`, and download from the container
maps to `legacy_scp = "outbound"`.

## Restricted SSH Users

Implemented in `tests/test_20_restricted_user.py`.

| Scenario | Hosts |
| --- | --- |
| Restricted user can invoke gateway help through host `sshd` `ForceCommand` | `ubuntu`, `rocky10` |
| Restricted user can list gateway targets | `ubuntu`, `rocky10` |
| Restricted user can run a container command through the gateway | `ubuntu`, `rocky10` |

Restricted-user tests skip Colima and all local-transport hosts, including the
Apple Container profile.

## HTTP API Transport

Implemented in `tests/test_30_http_api.py`.

The HTTP listener remains bound to host loopback. Each HTTP test writes a
temporary host config with a unique `127.0.0.1:<port>` listener, starts
`aw-gateway http` through the host transport, and sends HTTP requests through
an SSH local forward or directly to loopback for local hosts.

| Scenario | Hosts |
| --- | --- |
| Missing and incorrect bearer tokens return `401 unauthorized` | all enabled hosts |
| Unknown API routes return the stable JSON error envelope | all enabled hosts |
| `GET /api/v2/workspaces/targets` lists the configured target | all enabled hosts |
| `GET /api/v2/workspaces/status?target=<target>` returns target status | all enabled hosts |
| `GET /api/v2/workspaces/status/all` returns a status list | all enabled hosts |
| `POST /api/v2/workspaces/up` starts supported targets, with expected unsupported-operation behavior for local-listen Colima and Apple Container targets | all enabled hosts |
| `POST /api/v2/workspaces/stop` and `POST /api/v2/workspaces/remove` stop and remove a target | all enabled hosts |
| `POST /api/v2/workspaces/run` supports wait mode, output stream selection, nonzero exit reporting, and detach mode | all enabled hosts |
| Disconnecting an HTTP wait-mode `POST /api/v2/workspaces/run` terminates the in-container parent and child process tree | all enabled hosts |
| Closing a PTY through its WebSocket or sending SIGINT to the HTTP server terminates the guest parent and child processes | all enabled hosts |
| `POST /api/v2/workspaces/run` wait mode can project JSON stdout into `stdout_json` without escaping it as text | all enabled hosts |
| `POST /api/v2/workspaces/run` wait mode reports invalid JSON projection in `output_errors` while preserving command exit code and raw captured output | all enabled hosts |
| Invalid run requests return stable validation errors | all enabled hosts |
| `GET /api/v2/workspaces/launches` and launch detail routes expose launch metadata | all enabled hosts |
| `POST /api/v2/workspaces/launches/smoke-echo/run` validates typed variables and executes | all enabled hosts |
| Unknown launches and invalid launch variables return stable errors | all enabled hosts |
| A limited HTTP config blocks disabled `run`, `stop`, and `remove` actions with `403 disabled_action` | all enabled hosts |

## Cleanup, Timeouts, And Reaping

Implemented in `tests/test_35_cleanup_timeouts.py`.

These tests write temporary host configs derived from each host's deployed
host-local config, with idle grace and poll intervals reduced to one or two
seconds. The deployed smoke configs are not mutated.

| Scenario | Hosts |
| --- | --- |
| Gateway-owned `exit_container` idle cleanup stops the target after a short grace period | all enabled hosts |
| Agent-owned `exit_container` idle cleanup stops the target after a short grace period | `ubuntu`, `rocky10` |
| Agent-owned cleanup preserves the container while a `tmux`-named process appears in the container process table | `ubuntu`, `rocky10` |
| Agent-owned `reap_processes` remains paused while `tmux` is preserved, then terminates an unpreserved session process after the preserve process exits | `ubuntu`, `rocky10` |
| Ephemeral target `workspace.cleanup = "always"` removes the session workspace after a successful command | all enabled hosts |
| Interrupted foreground ephemeral `launch` cleans the session workspace after `SIGHUP` | all enabled hosts |
| Explicit ephemeral `remove --session-id` removes the session container and workspace | all enabled hosts |
| SSH-dispatched ephemeral `remove --session-id` removes the session container and workspace | all enabled hosts |

The preserve-process test starts a short-lived executable whose process
`comm` is `tmux`; this exercises the same process-table matching path as a
real tmux session without requiring package installation in the base smoke
image.

## Coverage Limits

The suite does not cover these behaviors:

- Controller-side generated SSH config use from the controller into Linux
  remote hosts.
- Concurrent lifecycle requests and stronger idempotence checks.
- Failure-diagnostics cases such as missing runtime binaries, missing images,
  bad lifecycle steps, and copied-back host logs.
