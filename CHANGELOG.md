# Changelog

## [Unreleased]

### Breaking Changes

- One [HTTP API](docs/http-api.md) now serves workspace actions and builds.
  Replace the old shared or anonymous listener with named caller keys and
  target grants. Use one listener per Gateway state directory and separate
  callers for different permissions. Move workspace requests to
  `/api/v2/workspaces/` and read error codes from `error`. The listener
  now accepts 32 concurrent workspace execution requests. Retry after
  another request finishes if you receive HTTP 429.
  The standard binary includes both Podman and
  Modal peer builds. This supersedes the build instructions in the #5
  and #6 entries below. Remove `--features peer` from build scripts.
  ([#10](https://github.com/kcosr/aw-gateway/pull/10))

### Added

- List live builds with `status farm --all --json` or `GET /api/v2/sessions`.
  Select ephemeral containers over SSH with `up` and `status` using the
  same `--session-id` as `run` and `stop`.
  ([#10](https://github.com/kcosr/aw-gateway/pull/10))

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

### Changed

- Speed up [`cp`](docs/cli.md#copy-files-and-directories) for trees of
  small files. Uploads and downloads use buffered writes and keep the
  transfer digest and staged publication checks. Success can precede
  the operating system's final write to disk.
  ([#11](https://github.com/kcosr/aw-gateway/pull/11))

### Fixed

- Wait for [Modal sandbox status](docs/guides/modal.md) to catch up when
  the command router becomes ready first. This avoids a false `not_ready`
  failure during startup. Update the Modal helper to pick up the fix.
  ([#11](https://github.com/kcosr/aw-gateway/pull/11))

- Gateway keeps [workspace cleanup](docs/http-api.md#capacity-and-shutdown)
  running after a client disconnects and allows up to 30 seconds on shutdown.
  Long workspace commands leave room for build status and cancellation.
  ([#10](https://github.com/kcosr/aw-gateway/pull/10))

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
