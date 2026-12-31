#!/usr/bin/env python3
"""Preview one release PR or deliberate pin update. Edit only with --apply.

Start at a freshly fetched origin/main. Provision trusted offline Cargo inputs
and clean sibling checkouts first. For --version, supply the independently
reviewed inventory for this base. For --pin, supply the full reviewed sibling
commit. Verify the diff, then pass its preview SHA-256 on a separate branch.
No fetch, branch change, commit, tag, push, publication or deployment occurs.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import difflib
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import changelog
import verify
from versions import (Inventory, check_lock, members, parse_json, product_version,
                      project_manifest, regular, require, toml, workspace)


def parse_pins(values: list[str]) -> dict[str, str]:
    pins = {}
    for value in values:
        name, _, commit = value.partition("=")
        require(name not in pins and name in verify.LIBRARIES and verify.OID.fullmatch(commit),
                f"expected one {name}=<40-character commit> per library")
        pins[name] = commit
    return pins


def sources(root: Path, product: str, updates: dict[str, str]) -> dict:
    """Check the old graph locally and bind supplied siblings to the intended pins."""
    identities = {product: verify.git_identity(root)}
    old = verify.verify_schema(root, product)
    require(updates.keys() <= old.keys(), f"{product} does not declare the requested siblings")
    for name, pin in old.items():
        selected = verify.git_identity(root.parent / name)
        if name in updates:
            require(selected["commit"] == updates[name] and selected["commit"] != pin["commit"],
                    f"expected a new {name} checkout at {updates[name]}, got {selected}")
        else:
            require(selected == pin, f"expected unchanged {name} at {pin}, got {selected}")
        verify.verify_schema(root.parent / name, name)
        identities[name] = selected
    return identities


def pin_edits(root, product, identities, updates, pr) -> dict[Path, bytes]:
    pins = verify.read_pins(root, product)
    log = changelog.current(root)
    notes = []
    link = ""
    if pr is not None:
        require(pr > 0, "expected a positive PR number")
        link = f" ([#{pr}](https://github.com/{verify.REPOSITORIES[product]}/pull/{pr}))"
    for name in sorted(updates):
        pins[name] = identities[name]
        title = name.replace("-", " ").title()
        notes.append(f"- Update {title} to `{updates[name][:12]}`.{link}")
    pending = log.add_dependencies(notes).pending
    if pr is not None:
        changelog.check_entries((root / "CHANGELOG.md").read_bytes().decode(), pending,
                                product, pr, False, updates)
    text = "schema_version = 1\n"
    for name in sorted(pins):
        pin = pins[name]
        text += (f'\n[dependencies.{name}]\ncommit = "{pin["commit"]}"\n'
                 f'tree = "{pin["tree"]}"\n')
    return {Path("DEPENDENCIES.toml"): text.encode(),
            Path("CHANGELOG.md"): log.render(pending).encode()}


def revise_manifest(path: Path, targets: dict[Path, str], product: str, new_version=None) -> bytes:
    """Edit only TOML values and verify the entire parsed document afterwards.

    Require simple assignment lines and inline path tables. A newly introduced
    representation must be reviewed before the mechanical edit can proceed.
    """
    original = path.read_bytes().decode()
    expected = tomllib.loads(original)
    by_path = project_manifest(expected, path.parent, targets, product, new_version)
    revised = original
    if new_version:
        table = "workspace.package" if workspace(product) else "package"
        pattern = (r"(?ms)(^\[" + re.escape(table) + r"\][^\n]*\n"
                   r"(?:(?!^\[).)*?^version[ \t]*=[ \t]*\")[^\"\n]+(\")")
        revised, count = re.subn(pattern, lambda m: m[1] + new_version + m[2], revised)
        require(count == 1, f"cannot locate one authoritative version in {path}")

    def replace_requirement(match):
        line = match[0]
        field = re.search(r'\bpath\s*=\s*"([^"]+)"', line)
        if field and field[1] in by_path:
            return re.sub(r'(\bversion\s*=\s*")[^"]+(")',
                          lambda m: m[1] + by_path[field[1]] + m[2], line)
        return line

    revised = re.sub(r"(?m)^[A-Za-z0-9_-]+\s*=\s*\{[^{}\n]+\}", replace_requirement, revised)
    require(tomllib.loads(revised) == expected, f"unsupported manifest layout in {path}")
    return revised.encode()


def resolve(root: Path, staged: Path, product: str, releases: dict[str, str]) -> set[Path]:
    """Let Cargo write the staged locks once, then use locked inputs exclusively."""
    targets = {}
    packages = {}
    for name, version in releases.items():
        for directory, package in members(staged.parent / name, name).items():
            targets[directory] = version
            packages[package] = version

    manifests = set(members(staged, product)) | {staged}
    locks = [staged]
    if "harness" in verify.POLICY[product]:
        harness = staged / "fixtures/consumer-harness"
        manifests.update(harness / name for name in verify.POLICY[product]["harness"]["members"].values())
        locks.append(harness)
    files = set()
    for directory in sorted(manifests):
        path = regular(staged, directory / "Cargo.toml")
        proposed = revise_manifest(path, targets, product,
                                   releases.get(product) if directory == staged else None)
        if path.read_bytes() != proposed:
            path.write_bytes(proposed)
            files.add(path.relative_to(staged))

    if files:
        for directory in locks:
            path = regular(staged, directory / "Cargo.lock")
            relative = path.relative_to(staged)
            subprocess.run(["cargo", "metadata", "--offline", "--format-version", "1"],
                           cwd=directory, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                           env=verify.cargo_env(directory), check=True)
            after = path.read_bytes()
            check_lock(regular(root, relative).read_bytes(), after, packages)
            files.add(relative)
    verify.verify_cargo(staged, product, offline=True)
    return files


@dataclass(frozen=True)
class Plan:
    product: str
    sources: dict
    inventory_sha256: str | None
    edits: dict[Path, tuple[bytes, bytes]]

    def digest(self) -> str:
        changes = {str(path): [sha256(blob).hexdigest() for blob in pair]
                   for path, pair in self.edits.items()}
        record = {"product": self.product, "sources": self.sources,
                  "inventory_sha256": self.inventory_sha256, "files": changes}
        return sha256(json.dumps(record, sort_keys=True, separators=(",", ":")).encode()).hexdigest()

    def diff(self):
        for path in sorted(self.edits):
            before, after = self.edits[path]
            yield from difflib.unified_diff(before.decode().splitlines(True),
                                            after.decode().splitlines(True),
                                            f"a/{path}", f"b/{path}")


def base_check(root: Path, head: str, *, applying: bool):
    main = verify.git(root, "rev-parse", "refs/remotes/origin/main^{commit}").decode().strip()
    require(main == head, "start a fresh release PR branch at the reviewed origin/main")
    if applying:
        branch = verify.git(root, "symbolic-ref", "HEAD").decode().strip()
        require(branch.startswith("refs/heads/") and branch not in ("refs/heads/main", "refs/heads/master"),
                "--apply requires a separate PR branch")


def preview(root: Path, product: str, *, version: str | None = None, inventory: Path | None = None,
            pins: dict[str, str] | None = None, pr: int | None = None) -> Plan:
    require(not root.is_symlink(), "expected a canonical product checkout")
    root = root.resolve()
    pins = pins or {}
    require(version or pins, "specify a release version or a pin update")
    require((version is not None) == (inventory is not None), "--version requires --inventory")
    require(pr is None or pins, "--pr applies to pin changes only")
    identities = sources(root, product, pins)
    base = identities[product]["commit"]
    base_check(root, base, applying=False)
    changelog.check(root, product)
    digest = None
    files = pin_edits(root, product, identities, pins, pr) if pins else {}
    releases = {name: product_version(toml(root.parent / name / "Cargo.toml"), name)
                for name in pins}
    if version:
        content = inventory.read_bytes()
        digest = sha256(content).hexdigest()
        facts = Inventory.read(parse_json(content), product, base)
        if not pins:
            verify.verify_cargo(root, product, offline=True)
        log = (changelog.Changelog.parse(files[Path("CHANGELOG.md")].decode())
               if pins else changelog.current(root))
        facts.validate(version, log.releases)
        local_tags = verify.git(root, "tag", "--list", f"v{version}", version)
        require(not local_tags, f"local tag already exists for {version}")
        day = datetime.now(timezone.utc).date()
        files[Path("CHANGELOG.md")] = log.freeze(
            version, day, facts.active_rc, *facts.withdrawals()).encode()
        releases[product] = version

    with tempfile.TemporaryDirectory(prefix="prepare-") as temp:
        parent = Path(temp).resolve()
        staged = parent / product
        for name in identities:
            source = root if name == product else root.parent / name
            shutil.copytree(source, parent / name, symlinks=True,
                            ignore=lambda d, _: {".git"} if Path(d) == source else set())
        for path, content in files.items():
            regular(staged, path).write_bytes(content)
        paths = resolve(root, staged, product, releases) | files.keys()
        changelog.check(staged, product)
        edits = {}
        for path in sorted(paths):
            before, after = regular(root, path).read_bytes(), regular(staged, path).read_bytes()
            if before != after:
                edits[path] = before, after
    require(sources(root, product, pins) == identities, "source selection changed during preview")
    return Plan(product, identities, digest, edits)


def replace(path: Path, before: bytes, after: bytes) -> None:
    """Guard each file against concurrent edits. Preserve its permissions."""
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        temp = Path(stream.name)
        try:
            stream.write(after)
            stream.close()
            temp.chmod(stat.S_IMODE(path.stat().st_mode))
            require(not path.is_symlink() and path.read_bytes() == before, f"{path} changed")
            os.replace(temp, path)
        finally:
            temp.unlink(missing_ok=True)


def apply(root: Path, plan: Plan, approved: str) -> None:
    require(plan.digest() == approved, "preview SHA-256 mismatch, review a fresh preview")
    root = root.resolve()
    base_check(root, plan.sources[plan.product]["commit"], applying=True)
    for name, identity in plan.sources.items():
        source = root if name == plan.product else root.parent / name
        require(verify.git_identity(source) == identity, f"{name} changed since preview")
    done = []
    try:
        for relative, (before, after) in plan.edits.items():
            replace(regular(root, relative), before, after)
            done.append((relative, before, after))
    except BaseException:
        for relative, before, after in reversed(done):
            replace(regular(root, relative), after, before)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--product", choices=verify.REPOSITORIES, required=True)
    parser.add_argument("--version", help="new release version, e.g. 0.2.0-rc.1")
    parser.add_argument("--pin", action="append", metavar="LIBRARY=COMMIT",
                        help="full reviewed sibling commit, optionally with --version")
    parser.add_argument("--inventory", type=Path, help="reviewed release inventory JSON")
    parser.add_argument("--pr", type=int, help="link this pin update to an existing PR")
    parser.add_argument("--apply", metavar="SHA256", help="edit only this reviewed preview")
    args = parser.parse_args()
    try:
        plan = preview(args.root, args.product, version=args.version, inventory=args.inventory,
                       pins=parse_pins(args.pin or []), pr=args.pr)
        sys.stdout.writelines(plan.diff())
        print(f"Preview SHA-256 {plan.digest()}")
        if args.apply:
            apply(args.root, plan, args.apply)
            print("Updated the PR working tree. Review the edits and run all required checks.")
        if args.pin:
            print("Describe the impact and include the canonical PR link before merge.")
    except (OSError, ValueError, TypeError, KeyError, AttributeError, verify.VerificationError,
            subprocess.CalledProcessError) as e:
        parser.exit(1, f"preparation failed: {e}\n")


if __name__ == "__main__":
    main()
