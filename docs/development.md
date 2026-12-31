# Contributing to AW Gateway

[AW Gateway](../README.md) · [Documentation](README.md)

Work from the Gateway source checkout. Deployment packages omit source
files and most scripts. Use [the build setup](deployment.md#build) for the
toolchain and pinned Runtime sibling. Keep registry versions locked.

## Make a change

Use `cargo build --locked` and focused tests while editing. Keep protocol
stdout clean, send diagnostics to stderr or logs and exercise configuration,
dispatch, paths and lifecycle decisions with offline fixtures. Update the
relevant [reference or guide](README.md) alongside the samples and tests.
Keep the root README focused on getting started. The changelog links to
headings there and in the Modal guide.

Open a pull request against `main` and describe its impact and any
dependency changes. Include the actual PR link on each new bullet under
`## [Unreleased]` in [CHANGELOG.md](../CHANGELOG.md). Use each applicable
category once, in order. Choose from Breaking Changes, Added, Changed,
Fixed, Security, Removed and Dependencies. Keep released sections intact.
Check the [release procedure](#release) for the base and PR number check.

## Local checks

Start with a clean commit and output-free sibling checkouts. Run the
verified release build before generating other outputs. Install
`cargo-audit` 0.22.2 for advisory checks and allow registry access for
locked downloads and yank checks. Run from the source root.

```bash
unset CARGO_TARGET_DIR
scripts/check-access-runtime-pin.sh
python3 -I -B scripts/release-tools/notices.py --product aw-gateway
python3 -I -B scripts/check-docs.py
python3 -I -B scripts/test-access-runtime-pin.py
python3 -I -B scripts/test-smoke-builds.py
python3 -I -B smoke/scripts/tests/test_bind_access_flow_resource_processes.py
python3 -I -B modal-helper/test_helper.py
python3 -I -B scripts/release-tools/changelog.py --product aw-gateway
scripts/check-advisories.sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
target/release/aw-gateway --config aw-gateway.sample.toml config validate
target/release/aw-gateway --config aw-gateway.modal.sample.toml config validate
target/release/aw-container-agent --config container-agent.sample.toml config validate
```

The documentation check covers local inline Markdown links and anchors
and `docs/` references in TOML comments. It checks tracked files and the
subset selected for deployment. Stage new files before running it. The Python fixtures check pin mutations, smoke build
staging, resource accounting and the Modal protocol without live hosts.
The tests in `tests/cli/commands.rs`, `tests/cli/launches.rs` and
`src/gateway/tests.rs` cover cancellation, workspace cleanup and grace
periods. See [smoke tests](guides/smoke.md) for real runtime coverage.

For packaging changes, use a separate clean checkout pair and
[build a package](deployment.md#deployment-packages). The builder runs
`scripts/test-package.py` after relocation. From the same source, rerun
`python3 -IB scripts/test-package.py "$PACKAGE"` for a standard package.
Add `--modal` for a bundle. See the [helper instructions](../modal-helper/README.md)
for standalone installation checks and the [Modal guide](guides/modal.md#controller-network-and-qualification)
for the optional billable test.

## Continuous integration

The `schema` job checks the declarations, changelog, documentation and
staging fixtures. A separate `pin` job reads `DEPENDENCIES.toml` from the
selected Git commit. Each build fetches the public Runtime repository,
checks that the pin is on the first-parent history of `main` and verifies
the checked-out commit and tree before running Cargo. No extra repository
secret or PR description marker is required.

For non-draft PRs targeting `main` and pushes to `main`, the workflow tests
Linux x86_64 and checks compilation for Linux ARM64 and macOS ARM64. The weekly
schedule covers advisory checks on `main`. Check the results for the
current revision and verify the change locally.

## Release

A Gateway release consists of the reviewed version in `Cargo.toml`, the
frozen notes in [CHANGELOG.md](../CHANGELOG.md) and an annotated
`v<version>` Git tag on the verified merge commit.

Prepare changes through reviewed PRs. Start each preparation on a fresh PR
branch at the current `origin/main`, with a clean Runtime sibling and the
required Cargo registry inputs available offline. Keep the reviewed tool
snapshot in `scripts/release-tools/` intact. Update it as a unit.

For a Runtime update, place the new reviewed commit in `../access-runtime`.
For a release, supply the reviewed version inventory described in
`scripts/release-tools/README.md` under “Prepare a release PR”.
Combine the two previews only when the changes are limited to the pin,
its dependency requirements, the lockfile, linked dependency notes and
release preparation.

```bash
# Preview a pin change. Use the approved full Git commit ID and PR number.
python3 -I -B scripts/release-tools/prepare.py --product aw-gateway \
  --pin "access-runtime=$RUNTIME_SHA" --pr "$PR"

# Preview a release after the pin PR has merged.
python3 -I -B scripts/release-tools/prepare.py --product aw-gateway \
  --version "$VERSION" --inventory "$INVENTORY"
```

Review the proposed diff and repeat the selected command with
`--apply "$PREVIEW_SHA256"` using the digest from that preview. Review the
resulting edits and the lockfile. Preparation leaves the branch uncommitted.
Add the PR link and user impact under `## [Unreleased]` in
[CHANGELOG.md](../CHANGELOG.md). For a pin change include the first 12 commit
characters under `### Dependencies`. A release PR freezes the existing notes,
resets Unreleased and needs no entry of its own. Check an ordinary PR against
its full base commit and PR number.

```bash
python3 -I -B scripts/release-tools/changelog.py --product aw-gateway \
  --base "$BASE_SHA" --pr "$PR_NUMBER"
```

For a release PR, also pass `--inventory "$INVENTORY"`. Repeat preparation
if the base changes. Check the version and dated changelog entry on the
reviewed PR head and verify that the merge has the same Git tree. With
maintainer authorization, create the annotated tag on that merge commit.

## Source layout

- `docs/` and `examples/` contain reference pages, deployment guides,
  image recipes and complete configurations. The root samples illustrate
  container, Modal and standalone agent settings.
- `src/bin/` and `src/cli.rs` define entrypoints and CLI arguments.
- `src/config.rs` - TOML schema, defaults, validation, and sample config.
- `src/gateway.rs` and `src/gateway/` - host-side CLI behavior, runtime
  orchestration, sessions, listeners, identity, and client config.
- `src/agent.rs` and `src/agent/` - in-container agent entrypoint, service
  supervision, control socket dispatch, SSH bridge, idle cleanup/reaper,
  process helpers, shared state, socket helpers, and status projection.
- `src/config/` - focused config support modules for targets, launches,
  includes, root inheritance, steps, agent config, validation, and template
  resolution.
- `src/runtime.rs` and `src/runtime/` - Podman, Docker, Colima, and Apple
  container command construction and runtime support.
- `src/ssh_dispatch.rs` - `SSH_ORIGINAL_COMMAND` parsing and restricted SSH
  dispatch.
- `src/gateway/copy/`, `src/gateway/modal/` and the reconciliation modules
  implement file transfers, Modal sessions and recovery.
- `modal-helper/` contains the controller helper and locked Python dependencies.
- `src/logging.rs` - tracing setup and rotating log files.
- `scripts/` contains source, advisory, documentation, packaging and
  fixture checks. `scripts/release-tools/` is a reviewed snapshot.
- `smoke/` contains the opt-in live harness and its inventory example.
- `assets/` - deployable host helpers and image integration files.
- `tests/` - deterministic tests for config, CLI, runtime rendering, assets,
  SSH dispatch, and control socket behavior.
