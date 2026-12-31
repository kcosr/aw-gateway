# Changelog

## [Unreleased]

### Added

- Let managed SSH sessions and individual services raise their soft core
  limit up to the runtime's ceiling. Enable [core limits for development](docs/services.md#core-limits-for-development)
  with `preserve_ssh_core_limit` or `preserve_core_limit` and recreate the
  container when the selection changes. Both settings default to off.
  ([#3](https://github.com/kcosr/aw-gateway/pull/3))

### Fixed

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
