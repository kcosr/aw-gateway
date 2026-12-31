# aw-gateway Agent Instructions

AW Gateway manages container workspaces and CLI-only Modal build sessions.
Start with the [operator README](README.md), [documentation index](docs/README.md)
and [contributor guide](docs/development.md).

## Repository authority

Keep `origin` pointed at `kcosr/aw-gateway`.

## Fast Bootstrap

Supply the `../access-runtime` Git checkout at the commit and tree in
`DEPENDENCIES.toml`. Use Python 3.11+, Git and the pinned Rust toolchain.
Keep registry dependencies locked. Start a verified build with clean,
output-free siblings. Follow the [local checks](docs/development.md#local-checks) from the Gateway root.

## Development

- Use `cargo build --locked` while editing. Verify clean commits separately
  before handoff. `scripts/check-access-runtime-pin.sh` validates sources
  and runs a locked release build of all four binaries.
- Keep `scripts/release-tools/` synchronized with a reviewed snapshot.
  Submit changes to the shared implementation first. Product-specific
  fixtures and checks belong outside the snapshot.
- Keep protocol/proxy modes quiet on stdout. Use stderr/logs for diagnostics.
- Keep implementation generic where possible. Deployment-specific behavior
  should usually be expressed through config, not hard-coded.
- Prefer deterministic offline tests for config, dispatch, path, and lifecycle
  decisions.
- Update the relevant reference, example and tests when changing a contract.
  Keep first use in `README.md`, deployment steps in `docs/guides/` and
  [navigation](docs/README.md) current. Run `python3 -I -B scripts/check-docs.py`
  after staging new files. Preserve anchors used by released notes.
- See the [source layout](docs/development.md#source-layout) for the
  responsibilities of each module and test suite.

## Changelog

- Add entries to `## [Unreleased]` in the root `CHANGELOG.md`. Use each
  applicable category once, in order. The categories are `Breaking Changes`,
  `Added`, `Changed`, `Fixed`, `Security`, `Removed` and `Dependencies`.
- Include user impact, setup or rollback instructions as needed and an
  inline PR link such as
  `([#123](https://github.com/kcosr/aw-gateway/pull/123))`.
  Runtime pin changes require the new 12-character commit prefix under
  `Dependencies`.
- Preserve released sections byte for byte. Only a reviewed release
  preparation may freeze the current entries and create an empty
  `## [Unreleased]` containing `_No unreleased changes._`.

## Releasing

Follow the [release instructions](docs/development.md#release). Use
`scripts/release-tools/prepare.py` for pin and release PRs. Review
the preview before applying it. Verify the current PR head and the merged
commit. A release consists of the reviewed version, frozen `CHANGELOG.md`
entry and annotated `v<version>` Git tag on that merge. Obtain maintainer
authorization before tagging.

For separately prepared [deployment packages](docs/deployment.md#deployment-packages),
keep each platform's executables and runtime assets together. Use the SSHD
files from the example matching the selected runtime.
