#!/usr/bin/env python3
"""Check the current changelog and optionally compare it with a reviewed PR base.

No sibling checkouts, private inputs or network access are needed. A release
reviewer independently authenticates inventory and exemption records. Supplying
a record to this local check does not grant permission to publish.
"""

from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass
from datetime import date, datetime, timezone
from pathlib import Path
import re
import sys
import tomllib

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import verify
from versions import (Inventory, Version, check_lock, check_versions, members, product_version,
                      project_manifest, read_json, regular, require, toml)

CATEGORIES = ("Breaking Changes", "Added", "Changed", "Fixed", "Security", "Removed",
              "Dependencies")
UNRELEASED = "## [Unreleased]"
EMPTY = "_No unreleased changes._"
WITHDRAWN = "_Withdrawn before publication._"
HEADING = re.compile(r"^## \[([^\]\n]+)\] - ([0-9]{4}-[0-9]{2}-[0-9]{2})$", re.M)
PR = re.compile(r"\[#([1-9][0-9]*)\]\(https://github\.com/([^/\s]+/[^/\s]+)/pull/([1-9][0-9]*)\)")


def entries(notes: str, *, historical=False) -> list[tuple[str, str]]:
    if notes == EMPTY and not historical:
        return []
    groups = list(re.finditer(r"^### (.*)$", notes, re.M))
    require(groups and groups[0].start() == 0, "expected a changelog category and bullet list")
    seen = []
    result = []
    for i, group in enumerate(groups):
        category = group[1]
        require(category in CATEGORIES and category not in seen,
                f"unknown or duplicate changelog category {category!r}")
        seen.append(category)
        end = groups[i + 1].start() if i + 1 < len(groups) else len(notes)
        section = notes[group.end():end].strip("\n")
        bullets = re.split(r"(?m)(?=^- )", section)
        require(len(bullets) > 1 and not bullets[0], f"empty or malformed category {category}")
        for bullet in bullets[1:]:
            bullet = bullet.rstrip("\n")
            first, *rest = bullet.splitlines()
            require(first[2:].strip(), f"empty bullet in {category}")
            for line in rest:
                # Existing frozen notes can end with Markdown reference definitions.
                reference = historical and re.fullmatch(r"\[#[0-9]+\]: https://\S+", line)
                require(not line or reference or (line.startswith("  ")
                        and not line.lstrip().startswith("#")), f"malformed line under {category}")
            result.append((category, bullet))
    if not historical:
        require(seen == sorted(seen, key=CATEGORIES.index), "changelog categories out of order")
    return result


def compose(bodies: list[str]) -> str:
    """Combine active RC notes and deltas by category, preserving the first copy."""
    groups = {key: {} for key in CATEGORIES}
    for body in bodies:
        for category, bullet in entries(body):
            groups[category].setdefault(" ".join(bullet.split()), bullet)
    return "\n\n".join(f"### {key}\n\n" + "\n".join(items.values())
                       for key, items in groups.items() if items)


def body(section: str) -> str:
    return section.partition("\n")[2].removeprefix(WITHDRAWN + "\n").strip("\n")


def history(text: str) -> dict[str, str]:
    """Keep the complete frozen sections so any history edit can be detected."""
    sections = {}
    headings = list(HEADING.finditer(text))
    for i, heading in enumerate(headings):
        version = str(Version.parse(heading[1]))
        require(version not in sections, f"duplicate release {version}")
        date.fromisoformat(heading[2])
        end = headings[i + 1].start() if i + 1 < len(headings) else len(text)
        section = text[heading.start():end]
        require(WITHDRAWN not in body(section), "invalid withdrawal annotation")
        entries(body(section), historical=True)
        sections[version] = section
    return sections


@dataclass(frozen=True)
class Changelog:
    prefix: str
    pending: str
    releases: dict[str, str]

    @classmethod
    def parse(cls, text: str) -> Changelog:
        require(text.startswith("# Changelog\n\n") and text.endswith("\n") and "\r" not in text,
                "expected # Changelog and LF line endings")
        headings = re.findall(r"^## (.*)$", text, re.M)
        require(headings and headings[0] == "[Unreleased]" and headings.count("[Unreleased]") == 1,
                "expected one ## [Unreleased] section before every release")
        prefix, rest = re.split(r"(?m)^## \[Unreleased\]\n", text, maxsplit=1)
        require(rest and not re.search(r"^#|^- ", prefix[len("# Changelog\n"):], re.M),
                "unexpected material before Unreleased")
        releases = history(rest)
        require(len(headings) == len(releases) + 1, "malformed release heading")
        first = HEADING.search(rest)
        pending = rest[:first.start() if first else len(rest)].strip("\n")
        entries(pending)
        return cls(prefix, pending, releases)

    def render(self, pending: str) -> str:
        result = self.prefix + UNRELEASED + "\n\n" + pending + "\n"
        return result + ("\n" + "".join(self.releases.values()) if self.releases else "")

    def add_dependencies(self, notes: list[str]) -> Changelog:
        pending = "" if self.pending == EMPTY else self.pending
        if "### Dependencies" not in pending.splitlines():
            pending = (pending + "\n\n" if pending else "") + "### Dependencies\n"
        return Changelog(self.prefix, pending + "\n" + "\n".join(notes), self.releases)

    def freeze(self, version: str, day: date, active: list[str], abandoned: set[str],
               retired: set[str] | frozenset[str] = frozenset()) -> str:
        """Keep each RC verbatim below the new delta or consolidated stable section."""
        target = Version.parse(version)
        require(version not in self.releases, f"duplicate release {version}")
        require(all(v in self.releases and WITHDRAWN not in self.releases[v] for v in active),
                "active RC notes are missing or withdrawn")
        kept = dict(self.releases)
        parts = [] if not target.final else [body(kept[v]) for v in active]
        for old, section in self.releases.items():
            if (old in abandoned or old in retired) and WITHDRAWN not in section:
                kept[old] = section.replace("\n", "\n" + WITHDRAWN + "\n", 1)
                if old in abandoned:
                    parts.append(body(section))
        notes = compose(parts + [self.pending]) if parts else self.pending
        require(notes and notes != EMPTY, "cannot freeze an empty release")
        stamped = f"## [{version}] - {day.isoformat()}\n\n{notes}\n"
        if kept:
            stamped += "\n"
        return Changelog(self.prefix, EMPTY, {version: stamped, **kept}).render(EMPTY)


def current(root: Path) -> Changelog:
    text = regular(root.resolve(), "CHANGELOG.md").read_bytes().decode("utf-8")
    return Changelog.parse(text)


def frozen_notes(root: Path, version: str) -> bytes:
    """Return the exact frozen Markdown body with a single trailing line feed."""
    section = current(root).releases.get(version)
    require(section and WITHDRAWN not in section, f"no publishable notes for {version}")
    return (body(section) + "\n").encode()


def at(root: Path, base: str, name: str) -> bytes | None:
    if not verify.git(root, "ls-tree", "-z", base, "--", name):
        return None
    return verify.git(root, "cat-file", "blob", f"{base}:{name}")


def links(text: str, product: str) -> set[int]:
    return {int(n) for n, repo, ref in PR.findall(text)
            if n == ref and repo == verify.REPOSITORIES[product]}


def check_entries(old: str, pending: str, product: str, pr: int | None, bootstrap: bool,
                  changed: dict[str, str]) -> None:
    before = Counter() if bootstrap else Counter(entries(Changelog.parse(old).pending))
    after = Counter(entries(pending))
    require(not before - after, "an existing Unreleased entry was removed or modified")
    added = list((after - before).elements())
    previous = links(old, product)
    expected = {pr} if pr is not None else links(pending, product) - previous
    require(expected - previous and any(links(note, product) & expected for _, note in added),
            "expected a new entry linking this repository's PR")
    if not bootstrap:
        for _, note in added:
            require(links(note, product) & expected,
                    "each new entry must link this repository's PR")
    dependencies = [PR.sub("", note) for category, note in added if category == "Dependencies"
                    and links(note, product) & expected]
    # A revision cannot be credited to an earlier library in the same note.
    labels = {lib: "[ -]".join(map(re.escape, lib.split("-")))
              for lib in verify.POLICY[product]["siblings"]}
    for name, commit in changed.items():
        revision = commit[:12]
        label = rf"(?i:\b{labels[name]}\b)"
        between = r"(?:(?!\b[0-9a-f]{12}\b|(?i:" + "|".join(labels.values()) + r")).)*?"
        pattern = label + between + rf"(?<![0-9a-f]){revision}(?![0-9a-f])"
        require(any(re.search(pattern, note, re.S) for note in dependencies),
                f"expected a Dependencies entry for {name} at {revision}")


def check_exemption(root: Path, product: str, base: str, record: dict) -> None:
    head = verify.git_identity(root)["commit"]
    require(set(record) == {"schema_version", "product", "head", "base", "approved_by", "reason"}
            and type(record["schema_version"]) is int and record["schema_version"] == 1
            and record["product"] == product and record["head"] == head and record["base"] == base
            and all(isinstance(record[k], str) and record[k].strip() for k in ("approved_by", "reason")),
            "expected reviewed exemption for this exact diff")
    paths = verify.git(root, "diff-tree", "-r", "-z", "--name-only", "--no-renames", base, head)
    changed = paths.decode().rstrip("\0").split("\0")
    require(all(path.startswith("tests/") or path.endswith(".md") for path in changed),
            "only reviewed test or editorial changes can be exempted")


def check_release(before: Changelog, text: str, version: str, previous: str,
                  facts: Inventory | None) -> None:
    heading = HEADING.search(text)
    require(heading and heading[1] == version, "release heading must match Cargo")
    day = date.fromisoformat(heading[2])
    require(day <= datetime.now(timezone.utc).date(), "future release preparation date")
    target = Version.parse(version)
    active = []
    abandoned = set()
    retired = set()
    if facts:
        facts.validate(version, before.releases)
        active = facts.active_rc
        abandoned, retired = facts.withdrawals()
    else:
        prior = Version.parse(previous)
        require(target >= prior or (previous not in before.releases and target.core == prior.core),
                "a lower version requires the reviewed retirement inventory")
        if not prior.final and previous in before.releases:
            require(target.core == prior.core, "closing an RC series requires reviewed inventory")
            for v, section in before.releases.items():
                rc = Version.parse(v)
                if rc.final or rc.core != target.core:
                    break
                if WITHDRAWN not in section:
                    active.insert(0, v)
    require(text == before.freeze(version, day, active, abandoned, retired),
            "release must freeze the complete notes, clear Unreleased and preserve history")


def check_stamp_diff(root: Path, base: str, product: str, version: str, changed: dict) -> None:
    """Review the committed release PR independently of the preparer's preview."""
    owned = members(root, product)
    targets = dict.fromkeys(owned, version)
    packages = dict.fromkeys(owned.values(), version)
    locked = toml(regular(root, "Cargo.lock"))["package"]
    allowed = {"CHANGELOG.md", "Cargo.toml", "Cargo.lock"}
    for lib in changed:
        shared = members(root.parent / lib, lib)
        versions = {p["version"] for p in locked if p["name"] in shared.values() and "source" not in p}
        require(len(versions) == 1, f"expected one version of {lib}")
        resolved = versions.pop()
        targets.update(dict.fromkeys(shared, resolved))
        packages.update(dict.fromkeys(shared.values(), resolved))
        allowed.add("DEPENDENCIES.toml")
    allowed.update((directory / "Cargo.toml").relative_to(root).as_posix() for directory in owned)
    if "harness" in verify.POLICY[product]:
        allowed.add("fixtures/consumer-harness/Cargo.lock")
        allowed.update(f"fixtures/consumer-harness/{name}/Cargo.toml"
                       for name in verify.POLICY[product]["harness"]["members"].values())
    paths = verify.git(root, "diff-tree", "-r", "-z", "--no-renames", "--name-only", base, "HEAD")
    for path in paths.decode().split("\0")[:-1]:
        require(path in allowed, f"unrelated release PR change in {path}")
        if path.endswith("Cargo.lock"):
            check_lock(at(root, base, path), regular(root, path).read_bytes(), packages)
        elif path.endswith("Cargo.toml"):
            current = regular(root, path)
            expected = tomllib.loads(at(root, base, path).decode())
            project_manifest(expected, current.parent, targets, product,
                             version if path == "Cargo.toml" else None)
            require(toml(current) == expected, f"unrelated manifest change in {path}")


def check(root: Path, product: str, *, base=None, pr=None, bootstrap=False, inventory=None,
          exemption=None) -> str:
    root = root.resolve()
    version = check_versions(root, product)
    text = regular(root, "CHANGELOG.md").read_bytes().decode()
    after = Changelog.parse(text)
    if base is None:
        require(not bootstrap and pr is None and inventory is None and exemption is None,
                "PR options require --base")
        return version

    require(verify.OID.fullmatch(base), "expected a full PR base commit")
    verify.git(root, "merge-base", "--is-ancestor", base, "HEAD")
    adopted = at(root, base, "scripts/release-tools/changelog.py") is not None
    require(bootstrap != adopted, "use --bootstrap only for the initial changelog adoption PR")
    old = (at(root, base, "CHANGELOG.md") or b"").decode()
    previous = product_version(tomllib.loads(at(root, base, "Cargo.toml").decode()), product)
    facts = Inventory.read(inventory, product, base) if inventory is not None else None
    pins = verify.read_pins(root, product)
    old_pins = at(root, base, "DEPENDENCIES.toml")
    prior = tomllib.loads(old_pins.decode())["dependencies"] if old_pins else {}
    changed = {name: pin["commit"] for name, pin in pins.items() if prior.get(name) != pin}

    if after.releases != history(old):
        require(not bootstrap and exemption is None,
                "release preparation requires a reviewed base without exemptions")
        check_stamp_diff(root, base, product, version, changed)
        before = Changelog.parse(old)
        if changed:
            # A combined pin and release PR can add only its linked dependency
            # notes to the reviewed backlog before the normal freeze.
            require(version in after.releases, "expected a new release heading")
            notes = body(after.releases[version])
            expected = {pr} if pr is not None else links(notes, product) - links(old, product)
            added = [entry for key, entry in entries(notes) if key == "Dependencies"
                     and links(entry, product) & expected]
            before = before.add_dependencies(added)
            check_entries(old, before.pending, product, pr, False, changed)
        check_release(before, text, version, previous, facts)
    else:
        if version != previous:
            require(facts and version == facts.stable and not facts.active_rc
                    and not Version.parse(previous).final
                    and facts.reservations.get(previous) in ("retired", "abandoned"),
                    "a version change requires release preparation or RC retirement proof")
        if exemption is not None:
            require(not bootstrap and text == old and version == previous and not changed,
                    "an exemption cannot alter versions, history or pins")
            check_exemption(root, product, base, exemption)
        else:
            check_entries(old, after.pending, product, pr, bootstrap, changed)
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--product", choices=verify.REPOSITORIES, required=True)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--base", help="full PR base commit")
    parser.add_argument("--pr", type=int, help="require this PR's canonical link")
    parser.add_argument("--bootstrap", action="store_true", help="one-time backlog reconciliation")
    parser.add_argument("--inventory", type=Path, help="trusted release inventory for this base")
    parser.add_argument("--exemption", type=Path, help="reviewed test or editorial exemption")
    args = parser.parse_args()
    try:
        version = check(args.root, args.product, base=args.base, pr=args.pr, bootstrap=args.bootstrap,
                        inventory=read_json(args.inventory) if args.inventory else None,
                        exemption=read_json(args.exemption) if args.exemption else None)
    except (OSError, ValueError, TypeError, KeyError, AttributeError, verify.VerificationError) as e:
        parser.exit(1, f"changelog check failed: {e}\n")
    print(f"{args.product} {version} changelog and owned versions verified")


if __name__ == "__main__":
    main()
