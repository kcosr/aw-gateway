# Changelog

## [Unreleased]

### Added

- Run successive worker processes in one offline [Modal VM](docs/guides/modal.md#run-a-live-worker)
  through the local `owner` command. Configure a separate worker-only
  target. Its files last until termination and hosted compute can incur
  charges. Use `stop` or `reconcile` to finish interrupted cleanup. Drain
  owners before rolling back.
  ([#9](https://github.com/kcosr/aw-gateway/pull/9))

- Run an [exclusive workspace owner](docs/guides/docker.md#prepare-an-owner-target)
  on native Linux Docker. Set `runtime.docker_host` to a local rootful
  Docker socket with user namespace remapping disabled. Omit `--restart`
  and `--rm` from Docker and Podman owner targets so Gateway can verify
  removal before releasing the workspace.
  ([#8](https://github.com/kcosr/aw-gateway/pull/8))

- Keep a worker and optional terminal sessions in one Linux Podman
  container with [local workspace ownership](docs/owner.md). Configure
  an exclusive target with `owner_profiles` and install the matching
  `aw-container-agent`. Set `owner_pty_slots` to change the four-terminal
  default or disable terminals. The worker has a separate slot.
  ([#7](https://github.com/kcosr/aw-gateway/pull/7))

- Send remote builds to an offline [Modal sandbox](docs/guides/peer-builds.md#build-on-modal)
  using the experimental `peer` build. Set `backend = "modal"` on the
  server profile and the client target. Both default to Podman. Only
  the server needs Modal credentials. Hosted compute can incur charges.
  ([#6](https://github.com/kcosr/aw-gateway/pull/6))

- Build on another Gateway with the experimental [peer build](docs/guides/peer-builds.md).
  Enable the `peer` Cargo feature on both ends to transfer files, run
  commands on Linux Podman and collect results after disconnecting. The
  feature replaces the HTTP listener in that build.
  ([#5](https://github.com/kcosr/aw-gateway/pull/5))

- Let managed SSH sessions and individual services raise their soft core
  limit up to the runtime's ceiling. Enable [core limits for development](docs/services.md#core-limits-for-development)
  with `preserve_ssh_core_limit` or `preserve_core_limit` and recreate the
  container when the selection changes. Both settings default to off.
  ([#3](https://github.com/kcosr/aw-gateway/pull/3))

### Fixed

- Preserve the owner's local control directory if the Docker daemon changes
  during shutdown. Retry cleanup against the original daemon.
  ([#9](https://github.com/kcosr/aw-gateway/pull/9))

- Refuse new work when Podman cannot verify a dedicated cgroup for a
  running container with structured limits and the `cgroupfs` manager.
  This also affects existing containers. [Check delegation](docs/guides/podman.md#check-resource-limits)
  and save files with `podman cp` before recreating an affected container.
  ([#4](https://github.com/kcosr/aw-gateway/pull/4))

## [0.11.1] - 2026-12-31

### Changed

- Migrated the existing codebase from private development to a public repository.

### Fixed

- Keep storage and CLI tests from reading or changing the host's
  configuration when it uses a custom configuration directory.
  ([#1](https://github.com/kcosr/aw-gateway/pull/1))
