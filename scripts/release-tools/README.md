# Release checks

This reviewed snapshot contains shared verification scripts and a
repository-specific `graph.json`. The graph covers this project and the
libraries it uses. It describes package ownership, dependency edges,
version rules and notice requirements. Only `DEPENDENCIES.toml` selects
sibling revisions. Standalone libraries have no sibling pins.

`SNAPSHOT.json` records the Git tree ID and file hashes of the generated
payload. Replace the snapshot as a unit in a PR. The independent release
check regenerates the expected files for this project and compares the
entire directory. A candidate cannot approve its own changes.

Use Python 3.11 or newer, Git and the Rust toolchain selected by the
repository. Run the commands from the repository root. Set `product` to
the canonical repository directory name from the development instructions.

## Check a proposed change

Supply any siblings named by `DEPENDENCIES.toml` beside the application
at the exact commits in the file. The libraries have no sibling requirement.
Use fresh checkouts or worktrees with complete Git history.
Disable line-ending conversion. Set aside
generated outputs and use a Cargo home without configuration overrides.

```bash
unset CARGO_TARGET_DIR
python3 -I -B scripts/release-tools/verify.py --product "$product"
python3 -I -B scripts/release-tools/changelog.py --product "$product" --base "$base" --pr "$pr"
```

`base` is the full reviewed base commit and `pr` is the PR number. Every
PR must include the current `main` as an ancestor. If it moves, update the
branch, inspect the resulting tree and repeat review and checks on the new
head. Use full history so the check can verify the base. Keep the PR merge
tree identical to the reviewed head. The
one-time adoption PR adds `--bootstrap` when its base predates this snapshot.
Omit both values and their flags for a structural check of an existing release.
Use `--independent` with the source verifier to require standalone Git history.
Use `--offline` with a prepared registry cache. The default can download
locked registry inputs, never a sibling. `--schema-only` works without
siblings and provides no evidence of the source commit or Cargo resolution.

Run verification before invoking build commands, installing web dependencies
or generating assets. Ignored files count as extra inputs. Local development
can use modified checkouts, but release verification requires pristine sources.
After fetching locked dependencies and preparing any web inputs, run

```bash
python3 -I -B scripts/release-tools/notices.py --product "$product"
```

Use `--write "$package"` to add the owned license and notice files plus
`DEPENDENCY_LICENSES.txt` to a new package, then `--check "$package"` to
compare them against the selected dependency sources. Run the repository's
own tests, advisory scans and build checks in addition to these commands.

## Write release notes

Open a PR and link it from each new bullet in `## [Unreleased]`
using `([#N](https://github.com/OWNER/REPOSITORY/pull/N))` with the actual
repository and number. Explain who is affected, what changes and any steps
needed to upgrade or roll back. Group entries once under each applicable
third-level heading in the following order.

1. Breaking Changes
2. Added
3. Changed
4. Fixed
5. Security
6. Removed
7. Dependencies

For each new pin include the library name and first 12 commit digits under
Dependencies. Keep released notes intact. Empty Unreleased sections contain
only `_No unreleased changes._`. Security entries identify disclosed issues
and affected components. Keep sensitive details out of public notes.

## Prepare a release PR

Start a clean PR branch from the current `origin/main` after fetching it.
Use a fresh directory outside the checkout for the reviewed inventory and
evidence. Supply a complete verified local Cargo cache. Preview the changes.

```bash
python3 -I -B scripts/release-tools/prepare.py --product "$product" \
  --version "$version" --inventory "$inventory"
```

The inventory describes the reviewed base, prior stable (or first version
floor), impact, canonical and any related tag and release histories,
reservations and active RCs. The reviewer must authenticate it separately.
Use `X.Y.Z` or `X.Y.Z-rc.N`. For a pin update, check out the reviewed
library beside this product, then supply `--pin "LIBRARY=$commit" --pr "$pr"`
with the actual library directory name and full commit. Repeat `--pin` for a
second library. A pin-only preview omits `--version` and `--inventory`.
Combine pin and release preparation only for a mechanical pin change with
its version requirements, locks, linked dependency notes and release stamp.
Merge changes to behavior and other user-facing notes in an earlier PR.

Review the diff and repeat the exact preview command with
`--apply "$preview_sha256"` to edit this branch. A changed preview requires
fresh review. Inspect all changed lock entries. Prepare again if main moves.
After committing the changes, repeat source and changelog verification and
all product checks. Keep one merge commit per reviewed PR on main.

A release PR moves the notes into a dated section using the UTC
preparation date, then resets `Unreleased`. Keep RC notes below the
final section. Check the version and dated notes on the actual merge
commit. With maintainer authorization, create an annotated `v<version>`
tag on that commit. The tag identifies the release and `CHANGELOG.md`
at the tag contains its release notes. These scripts never create tags.
