# AW Gateway documentation

[Run your first command](../README.md#run-a-command-in-a-workspace) or
[build and package Gateway](deployment.md). Examples assume you run commands
from the checkout or package root unless a guide says otherwise.

## Deploy a workspace

| Environment | Access | Start here |
| --- | --- | --- |
| Linux with Podman | Runtime exec, local SSH, managed SSH | [Podman](guides/podman.md) |
| Linux with Docker | Runtime exec, local SSH, managed SSH | [Docker](guides/docker.md) |
| macOS with a Colima VM | Runtime exec or local SSH | [Colima](guides/colima.md) |
| Apple silicon with macOS 26 or later | Runtime exec or local SSH | [Apple Container](guides/apple-container.md) |
| Remote build VM | Host CLI or [peer profile](guides/peer-builds.md#build-on-modal), one disposable disk per session | [Modal](guides/modal.md) and [controller setup](../modal-helper/README.md) |

## Work with a target

- [Command line](cli.md) lists commands and options for the host and
  guest programs. [Copy files](cli.md#copy-files-and-directories)
  between the host and a target without SSH.
- [SSH and local access](ssh.md) covers client keys, managed accounts,
  listeners, direct ports and [transfer policy](ssh.md#transfer-policy-and-dispatch-permissions).
- [Exclusive owner sessions](owner.md) let a local controller open worker
  pipes on Podman, Docker or Modal. Podman and Docker also support terminals.
- [Named launches](launches.md) combine setup steps with a final command
  and validated inputs.
- [HTTP API](http-api.md) covers listener setup, permissions, requests,
  responses and WebSocket terminals for container targets.
- [Peer builds](guides/peer-builds.md) covers the experimental session API
  for Podman and Modal, including uploads, remote commands and downloads.

## Configure and operate Gateway

- [Gateway configuration](configuration.md) explains config selection,
  targets, identity, mounts, templates, environment and logs.
  Compare the [Gateway sample](../aw-gateway.sample.toml) with the
  [Modal sample](../aw-gateway.modal.sample.toml).
- [Networking and resources](resources.md) describes creation settings,
  supported limits, size selection and recovery after a mismatch.
- [Container lifecycle](lifecycle.md) covers hooks, readiness, idle cleanup,
  cancellation and [recovery with `reconcile`](lifecycle.md#recovering-interrupted-cleanup).
- [Container agent services](services.md) covers service dependencies,
  health, user controls and environment. See the
  [standalone agent sample](../container-agent.sample.toml).
- [Firewall policy](guides/firewall.md), [proxies and CA trust](guides/proxy.md)
  and the [Access Flow relay](access-flow.md) cover optional network policy,
  [identity tokens](access-flow.md#identity-tokens) and certificate rotation.

## Develop and verify

[Contributor instructions](development.md) cover the source layout,
local gates, CI and release procedure. [Smoke tests](guides/smoke.md)
require separate preparation for live hosts. Read the
[changelog](../CHANGELOG.md) for version-specific upgrade steps.
