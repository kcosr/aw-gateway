"""Version rules shared by release preparation and independent review."""

from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path
import re
import tomllib

import verify


def require(condition, message):
    if not condition:
        raise ValueError(message)


def parse_json(content: bytes) -> dict:
    def unique(items):
        result = {}
        for key, value in items:
            require(key not in result, f"duplicate JSON key {key!r}")
            result[key] = value
        return result

    record = json.loads(content, object_pairs_hook=unique)
    require(isinstance(record, dict), "expected a JSON object")
    return record


def read_json(path: Path) -> dict:
    return parse_json(path.read_bytes())


@dataclass(frozen=True, order=True)
class Version:
    """Order stable after its RCs, independently of RC targets on other lines."""

    core: tuple[int, int, int]
    final: bool
    candidate: int

    @classmethod
    def parse(cls, value: str) -> Version:
        try:
            parts = verify.version_parts(value)
        except verify.VerificationError as error:
            raise ValueError(str(error)) from error
        return cls(parts[:3], not parts[3], parts[3])

    def __str__(self) -> str:
        core = ".".join(map(str, self.core))
        return core if self.final else f"{core}-rc.{self.candidate}"


def regular(root: Path, relative: str | Path) -> Path:
    """All writable inputs are existing regular files inside this checkout."""
    path = root / relative
    require(path.is_relative_to(root) and path.resolve() == path and path.is_file(),
            f"expected a regular file inside {root}: {relative}")
    return path


def toml(path: Path) -> dict:
    with path.open("rb") as stream:
        return tomllib.load(stream)


def workspace(product: str) -> bool:
    require(product in verify.REPOSITORIES, f"unknown product {product}")
    return verify.POLICY[product]["workspace"]


def product_version(manifest: dict, product: str) -> str:
    owner = manifest["workspace"] if workspace(product) else manifest
    return str(Version.parse(owner["package"]["version"]))


def members(root: Path, product: str) -> dict[Path, str]:
    """Owned package directories. Fixtures and upstream forks are independent."""
    return {root / path: name for name, path in verify.POLICY[product]["members"].items()}


def check_versions(root: Path, product: str) -> str:
    """Check all package versions, publication guards and lockfiles without Cargo."""
    verify.verify_schema(root, product)
    return product_version(toml(regular(root.resolve(), "Cargo.toml")), product)


def dependencies(manifest: dict):
    """Yield references to local Cargo specifications, including target tables."""
    for scope in [manifest, manifest.get("workspace", {}), *manifest.get("target", {}).values()]:
        for table in ("dependencies", "build-dependencies", "dev-dependencies"):
            for spec in scope.get(table, {}).values():
                if isinstance(spec, dict) and "path" in spec:
                    yield spec


def project_manifest(document, directory, targets, product, version=None):
    """Set only the owner version and exact local requirements in a parsed manifest."""
    if version is not None:
        owner = document["workspace"] if workspace(product) else document
        owner["package"]["version"] = version
    by_path = {}
    for dep in dependencies(document):
        dest = (directory / dep["path"]).resolve()
        if dest in targets:
            dep["version"] = "=" + targets[dest]
            by_path[dep["path"]] = dep["version"]
    return by_path


def check_lock(before: bytes, after: bytes, packages: dict[str, str]) -> None:
    """A version edit must not refresh a registry package, feature edge or fork."""
    expected = tomllib.loads(before.decode())
    for package in expected["package"]:
        if "source" not in package and package["name"] in packages:
            package["version"] = packages[package["name"]]
    require(tomllib.loads(after.decode()) == expected,
            "unexpected lock change beyond selected package versions, review separately")


@dataclass(frozen=True)
class Inventory:
    """Facts supplied by the reviewer. Authentication belongs to the controller."""

    stable: str | None
    floor: tuple[int, int, int]
    impact: str
    tags: set[str]
    reservations: dict[str, str]
    active_rc: list[str]

    @classmethod
    def read(cls, record: dict, product: str, base: str) -> Inventory:
        fields = {"schema_version", "product", "base", "stable", "impact", "repositories",
                  "reservations", "active_rc"}
        if record.get("stable") is None:
            fields.add("first")
        require(set(record) == fields and type(record["schema_version"]) is int
                and record["schema_version"] == 1, "unexpected release inventory schema")
        require(record["product"] == product and record["base"] == base,
                "inventory must describe this product at the reviewed main commit")
        floor = Version.parse(record["stable"] if record["stable"] is not None else record["first"])
        require(floor.final, "the stable release or first approved minimum must be stable")
        require(record["impact"] in ("patch", "feature", "breaking", "first-major"),
                "impact must be patch, feature, breaking or first-major")

        expected = {verify.REPOSITORIES[product], *verify.POLICY[product]["related_repositories"]}
        repos = record["repositories"]
        require(isinstance(repos, dict) and set(repos) == expected,
                f"expected tag and release inventories for {sorted(expected)}")
        tags = set()
        for repository, refs in repos.items():
            require(isinstance(refs, dict) and set(refs) == {"tags", "releases"},
                    f"incomplete inventory for {repository}")
            for values in refs.values():
                require(isinstance(values, list) and all(isinstance(v, str) and v for v in values)
                        and len(values) == len(set(values)), f"invalid inventory for {repository}")
                tags.update(value.removeprefix("v") for value in values)

        reserved = record["reservations"]
        require(isinstance(reserved, dict), "expected a map of reserved versions")
        for version, status in reserved.items():
            Version.parse(version)
            require(status in ("reserved", "published", "abandoned", "retired"),
                    f"invalid reservation for {version}")
            require(status != "abandoned" or version not in tags,
                    f"cannot withdraw tagged version {version}")
        active = record["active_rc"]
        require(isinstance(active, list), "expected active_rc array")
        candidates = [Version.parse(v) for v in active]
        require(candidates == sorted(set(candidates))
                and len({v.core for v in candidates}) <= 1
                and all(not v.final and reserved.get(str(v)) in ("reserved", "published")
                        for v in candidates), "expected one ordered, reserved RC series")
        return cls(record["stable"], floor.core, record["impact"], tags, reserved, active)

    def validate(self, proposed: str, history) -> None:
        target = Version.parse(proposed)
        used = self.tags | self.reservations.keys() | set(history)
        require(proposed not in used, f"version {proposed} is already used or reserved")
        for prior in history:
            v = Version.parse(prior)
            if v.core > self.floor or (self.stable is None and v.core == self.floor):
                require(prior in self.active_rc or self.reservations.get(prior)
                        in ("retired", "abandoned"), f"unreconciled version {prior} above floor")
        major, minor, patch = self.floor
        minimum = self.floor
        if self.impact == "first-major":
            # An abandoned first stable stamp still reserves its number. Advance
            # through consecutive failed stamps only, never infer a jump from a tag.
            next_patch = 0
            while (failed := f"1.0.{next_patch}") in history and self.reservations.get(
                    failed) in ("abandoned", "retired"):
                next_patch += 1
            require((major < 1 or (self.stable is None and self.floor == (1, 0, 0)))
                    and target.core == (1, 0, next_patch),
                    f"first-major selects 1.0.{next_patch}")
        elif self.stable is not None:
            if self.impact == "breaking" and major:
                minimum = (major + 1, 0, 0)
            elif self.impact in ("breaking", "feature"):
                minimum = (major, minor + 1, 0)
            else:
                minimum = (major, minor, patch + 1)
        if major == 0 and target.core[0]:
            require(self.impact == "first-major", "1.0 requires an explicit first-major decision")
        require(target.core >= minimum, f"{proposed} is below the reviewed version floor")
        if self.active_rc:
            series = Version.parse(self.active_rc[-1]).core
            final = ".".join(map(str, series))
            failed = self.reservations.get(final) == "abandoned" and final in history
            require(series == target.core or (failed and target.core > series),
                    "close the active RC series before changing its target")
        if not target.final:
            stable = ".".join(map(str, target.core))
            require(stable not in used, f"RC target {stable} is already reserved")
            for prior in used:
                if re.fullmatch(re.escape(stable) + r"-rc\.[1-9][0-9]*", prior):
                    require(Version.parse(prior) < target, f"RC number must exceed {prior}")

    def withdrawals(self) -> tuple[set[str], set[str]]:
        """Failed stamps carry their notes. Retired RC-only work stays out of a rescue."""
        retry = {v for v, status in self.reservations.items() if status == "abandoned"}
        retired = {v for v, status in self.reservations.items() if status == "retired"
                   and not Version.parse(v).final and v not in self.tags}
        return retry, retired
