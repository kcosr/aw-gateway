#!/usr/bin/env python3
"""Verify reviewed Git and Cargo inputs before creating any build output.

Run with Python 3.11+ and -I -B to leave the inputs untouched. No operation
changes a checkout or fetches a sibling. Registry access can be disabled with
--offline. An independent checkout has its own complete Git history. Archive
metadata, refs, ZIP safety and transport digests are checked at import, before
making these clean checkouts. Run as the checkout owner. Keep writable Cargo
caches outside the inputs and use the selected toolchain in every build.

read_pins(root, product) returns only the declared sibling identities.
verify_sources(root, product) adds raw Git checks and the product's identity.
verify(root, product) additionally requires all locked Cargo checks. Each
identity is {"commit": <full ID>, "tree": <full ID>}. Failures raise
VerificationError. The programmatic verify_cargo() checks a preparation
workspace only, and cannot establish source identity.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tomllib


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from .policy import load
else:
    from policy import load


POLICY = load(Path(__file__).resolve().with_name("graph.json").read_bytes())
REPOSITORIES = {name: data["repository"] for name, data in POLICY.items()}
LIBRARIES = tuple(name for name, data in POLICY.items() if not data["siblings"])
SHARED = {crate: lib for lib in LIBRARIES for crate in POLICY[lib]["members"]}
RESERVED = tuple(prefix for lib in LIBRARIES for prefix in POLICY[lib]["reserved_prefixes"])
OID = re.compile(r"[a-f0-9]{40}")
VERSION = re.compile(r"\.".join([r"(0|[1-9][0-9]*)"] * 3) + r"(?:-rc\.([1-9][0-9]*))?")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
KINDS = {"dependencies": None, "dev-dependencies": "dev", "build-dependencies": "build"}


class VerificationError(Exception):
    """A required identity, source check or resolution check failed."""


def require(condition, message):
    if not condition:
        raise VerificationError(message)


def version_parts(value):
    """Return bounded SemVer components. A missing release candidate number maps to zero."""
    match = isinstance(value, str) and VERSION.fullmatch(value)
    require(match and all(len(n or "") <= 20 for n in match.groups()),
            f"expected X.Y.Z or X.Y.Z-rc.N, got {value!r}")
    parts = tuple(int(n or 0) for n in match.groups())
    require(max(parts) < 2**64, f"out-of-range version {value!r}")
    return parts


def table(value, where):
    require(isinstance(value, dict), f"{where} must be a table")
    return value


def toml(path):
    try:
        require(path.is_file() and not path.is_symlink(), f"expected regular file {path}")
        with path.open("rb") as f:
            return tomllib.load(f)
    except (OSError, ValueError) as e:
        raise VerificationError(f"cannot read {path}: {e}") from e


def read_pins(root, product):
    """Check the sole revision authority without resolving any sibling path."""
    require(product in POLICY, f"unknown product {product!r}")
    path = Path(root) / "DEPENDENCIES.toml"
    siblings = POLICY[product]["siblings"]
    require(not os.path.lexists(Path(root) / "RUNTIME_COMMIT"), "obsolete RUNTIME_COMMIT")
    if not siblings:
        require(not os.path.lexists(path), f"{product} must not have {path.name}")
        return {}
    doc = toml(path)
    require(set(doc) == {"schema_version", "dependencies"} and
            type(doc["schema_version"]) is int and doc["schema_version"] == 1,
            f"{path} requires integer schema_version = 1 and dependencies only")
    pins = table(doc["dependencies"], str(path))
    require(set(pins) == set(siblings),
            f"{path} expected {siblings}, observed {sorted(pins)}")
    for name, pin in pins.items():
        require(set(table(pin, name)) == {"commit", "tree"}, f"{name} requires commit and tree only")
        for key, value in pin.items():
            require(isinstance(value, str) and OID.fullmatch(value),
                    f"{path} {name}.{key} must be a full lowercase Git ID")
    return pins


def _run(root, args, env):
    try:
        result = subprocess.run(args, cwd=root, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError as e:
        raise VerificationError(f"cannot run {args[0]} in {root}: {e}") from e
    if result.returncode:
        error = result.stderr.decode(errors="replace").strip()
        if args[0] == "git" and "dubious ownership" in error:
            raise VerificationError(f"{root} must be staged and verified as the checkout owner")
        raise VerificationError(f"{root}: {' '.join(args)} exited {result.returncode}: {error}")
    return result.stdout


def git(root, *args):
    """Run local read-only Git plumbing with no ambient repository overrides."""
    # Use plumbing without invoking filters, hooks, external diffs or a pager.
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               GIT_NO_REPLACE_OBJECTS="1", GIT_NO_LAZY_FETCH="1",
               GIT_OPTIONAL_LOCKS="0", GIT_ALLOW_PROTOCOL="")
    return _run(root, ["git", "-c", "core.fsmonitor=false", "-c",
                       f"core.hooksPath={os.devnull}", *args], env)


def _check_store(root, independent):
    dot = root / ".git"
    require(not dot.is_symlink() and (dot.is_dir() or (not independent and dot.is_file())),
            f"{root} requires {'independent ' if independent else ''}Git metadata")
    top = os.fsdecode(git(root, "rev-parse", "--show-toplevel").rstrip(b"\r\n"))
    require(Path(top).resolve() == root, f"expected Git root {root}, observed {top}")
    common = os.fsdecode(git(root, "rev-parse", "--path-format=absolute",
                              "--git-common-dir").rstrip(b"\r\n"))
    store = Path(common).resolve()
    if dot.is_dir():
        require(store == dot, f"external Git store at {root}")
    else:
        local = Path(os.fsdecode(git(root, "rev-parse", "--absolute-git-dir").rstrip(b"\r\n")))
        pointer = os.fsdecode((local / "gitdir").read_bytes().rstrip(b"\r\n"))
        require(local.resolve().parent == store / "worktrees" and (local / pointer).resolve() == dot,
                f"expected a registered linked worktree at {root}")
    require(not os.path.lexists(store / "info/grafts") and
            not git(root, "for-each-ref", "--format=%(refname)", "refs/replace"),
            f"{root} contains grafts or replacement refs")
    if not independent:
        return
    require(git(root, "rev-parse", "--is-shallow-repository").strip() == b"false",
            f"{root} needs its own complete history")
    for name in ("objects/info/alternates", "objects/info/http-alternates", "commondir",
                 "shallow", "config.worktree"):
        require(not os.path.lexists(dot / name), f"{root} contains forbidden Git file {name}")
    keys = git(root, "config", "--local", "--name-only", "--list").lower().splitlines()
    for key in keys:
        require(not key.startswith((b"fsck.", b"include.", b"includeif.",
                                    b"extensions.partialclone", b"extensions.worktreeconfig"))
                and not key.endswith((b".promisor", b".partialclonefilter")),
                f"{root} contains incompatible Git configuration")
    for entry in dot.rglob("*"):
        require(not entry.is_symlink() and not entry.name.endswith(".promisor"),
                f"shared or partial Git store in {root}")
    git(root, "fsck", "--strict", "--full", "--no-dangling")


def _blob(path, mode):
    attrs = path.lstat()
    # Recompute the Git object name over raw bytes, bypassing index flags,
    # filesystem timestamp shortcuts, text conversion and clean filters.
    digest = hashlib.sha1(usedforsecurity=False)
    if mode == b"120000":
        require(stat.S_ISLNK(attrs.st_mode), f"expected symlink at {path}")
        target = os.fsencode(os.readlink(path))
        digest.update(f"blob {len(target)}\0".encode())
        digest.update(target)
    else:
        require(stat.S_ISREG(attrs.st_mode), f"expected regular file at {path}")
        if os.name != "nt":  # Windows has no POSIX executable bit. Index modes are still checked.
            require(bool(attrs.st_mode & stat.S_IXUSR) == (mode == b"100755"),
                    f"executable mode differs at {path}")
        digest.update(f"blob {attrs.st_size}\0".encode())
        with path.open("rb") as f:
            for block in iter(lambda: f.read(1024 * 1024), b""):
                digest.update(block)
    return digest.hexdigest().encode()


def _check_tree(root, tree):
    files = {}
    directories = set()
    index = []
    for record in git(root, "ls-tree", "-rz", tree).split(b"\0")[:-1]:
        info, raw_path = record.split(b"\t", 1)
        mode, kind, oid = info.split()
        path = root / os.fsdecode(raw_path)
        require(kind == b"blob" and mode in (b"100644", b"100755", b"120000")
                and path.is_relative_to(root) and ".." not in path.parts and path not in files,
                f"unsupported tracked entry {path}")
        files[path] = (mode, oid)
        directories.update(root / p for p in path.relative_to(root).parents)
        index.append(mode + b" " + oid + b" 0\t" + raw_path + b"\0")
    require(b"".join(index) == git(root, "ls-files", "--stage", "-z"),
            f"{root} staged contents differ from tree {tree}")

    pending = [root]
    while pending:
        for path in pending.pop().iterdir():
            if path == root / ".git":
                continue
            if path in directories:
                require(path.is_dir() and not path.is_symlink(), f"invalid directory {path}")
                pending.append(path)
                continue
            require(path in files, f"unexpected input {path}, including ignored files")
            mode, oid = files.pop(path)
            if mode == b"120000":
                dest = path.resolve(strict=True)
                require(not os.path.isabs(os.readlink(path)) and dest.is_relative_to(root)
                        and not dest.is_relative_to(root / ".git"), f"unsafe symlink {path}")
            require(_blob(path, mode) == oid, f"raw contents differ at {path}")
    if files:
        raise VerificationError(f"missing tracked input {next(iter(files))}")


def _root(path):
    path = Path(path)
    require(path.is_dir() and not path.is_symlink(), f"expected checkout directory {path}")
    return path.resolve()


def git_identity(root, *, independent=False):
    """Require the index, every path, every raw blob and HEAD to agree."""
    try:
        root = _root(root)
        _check_store(root, independent)
        commit, tree = git(root, "rev-parse", "HEAD^{commit}", "HEAD^{tree}").decode().splitlines()
        require(OID.fullmatch(commit) and OID.fullmatch(tree), f"invalid Git identity in {root}")
        _check_tree(root, tree)
        return {"commit": commit, "tree": tree}
    except (OSError, ValueError, RuntimeError) as e:
        raise VerificationError(f"cannot verify {root}: {e}") from e


def verify_sources(root, product, *, independent=False):
    """Verify Git only, for smoke checks which consume already-built binaries."""
    root = _root(root)
    identities = {product: git_identity(root, independent=independent)}
    for name, pin in read_pins(root, product).items():
        sibling = root.parent / name
        try:
            require(sibling != root, f"{root} cannot be its own sibling")
            identity = git_identity(sibling, independent=independent)
            require(identity == pin, f"observed {identity}")
        except VerificationError as e:
            raise VerificationError(f"{product} expected {sibling} {pin}: {e}") from e
        identities[name] = identity
    return identities


def _check_manifest_paths(root, product):
    allowed = {"Cargo.toml"} | {(Path(path) / "Cargo.toml").as_posix()
                               for path in POLICY[product]["members"].values()}
    rule = POLICY[product]
    if rule.get("fork_owner") == product:
        allowed.update(f"third_party/{fork}/Cargo.toml" for fork in rule["forks"])
    if "harness" in rule:
        allowed.update((Path("fixtures/consumer-harness") / name / "Cargo.toml").as_posix()
                       for name in ("", *rule["harness"]["members"].values()))
    for raw in git(root, "ls-files", "-z").split(b"\0")[:-1]:
        name = os.fsdecode(raw)
        if Path(name).name == "Cargo.toml":
            require(name in allowed, f"unreviewed Cargo manifest {root / name}")
        if name.endswith((".cargo/config", ".cargo/config.toml")):
            require(rule["cargo_config"] and name == ".cargo/config.toml",
                    f"unreviewed Cargo configuration {root / name}")


def cargo_env(root):
    """Reject ambient Cargo source, compiler, target and configuration overrides."""
    root = _root(root)
    env = dict(os.environ)
    allowed = {"CARGO_HOME", "CARGO_INCREMENTAL", "CARGO_BUILD_JOBS", "CARGO_TERM_COLOR",
               "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG", "CARGO_NET_OFFLINE",
               "CARGO_NET_RETRY", "CARGO_HTTP_CAINFO", "CARGO_HTTP_TIMEOUT"}
    for key in env:
        if key.startswith(("CARGO_", "RUSTC", "RUSTDOC")) or key in {
                "RUSTFLAGS", "RUSTUP_TOOLCHAIN", "RUSTUP_OVERRIDE_TOOLCHAIN"}:
            require(key in allowed, f"remove {key} before Cargo verification")
    home = Path(env.get("CARGO_HOME", Path.home() / ".cargo"))
    require(home.is_absolute() and not home.resolve().is_relative_to(root),
            "use an absolute CARGO_HOME outside the source tree")
    for config_dir in (home, *(p / ".cargo" for p in root.parents)):
        for file in ("config.toml", "config"):
            path = config_dir / file
            require(not os.path.lexists(path), f"unexpected Cargo configuration {path}")
    require(not os.path.lexists(root / ".cargo/config"), "obsolete .cargo/config")
    config = root / ".cargo/config.toml"
    if os.path.lexists(config):
        cfg = toml(config)
        require(any(cfg == rule["cargo_config"] for rule in POLICY.values())
                and all(item["force"] is True for item in cfg["env"].values()),
                f"unexpected Cargo configuration {config}")
    env.update(CARGO_TERM_COLOR="never", RUSTUP_AUTO_INSTALL="0")
    return env


def _toolchain(root, ws, env):
    """Pin both tools even when rustup is absent or has a directory override."""
    doc = toml(root / "rust-toolchain.toml")
    policy = table(doc.get("toolchain"), "toolchain")
    channel = policy.get("channel")
    require(set(doc) == {"toolchain"} and set(policy) <= {"channel", "components"}
            and version_parts(channel)[3] == 0, f"{root} requires a fixed release toolchain")
    require(not os.path.lexists(root / "rust-toolchain"), "alternate toolchain selector")
    if ws != root:
        for directory in (ws, ws.parent):
            require(not os.path.lexists(directory / "rust-toolchain.toml")
                    and not os.path.lexists(directory / "rust-toolchain"),
                    f"nested toolchain selector at {directory}")
    for name in ("rustc", "cargo"):
        observed = _run(ws, [name, "--version"], env).decode().split()[:2]
        require(observed == [name, channel],
                f"{ws} expected {name} {channel}, observed {' '.join(observed)}")


def _private(name):
    return name in SHARED or name.startswith(RESERVED)


def _relative(source, dest):
    return Path(os.path.relpath(dest, source)).as_posix()


def _edges(policy):
    expected = {}
    for block in policy.get("direct", []):
        for spec in block["crates"]:
            name, *features = spec.split("/")
            key = (block["from"], KINDS[block["kind"]], block.get("target"), name)
            expected[key] = features
    return expected


def _compare(actual, expected, description):
    if actual == expected:
        return
    def diff(a, b):
        return sorted(str(k) for k in a if k not in b or a[k] != b[k])
    raise VerificationError(f"{description} mismatch, missing or changed {diff(expected, actual)}, "
                            f"unexpected or changed {diff(actual, expected)}")


def _lock(path, expected):
    locked = {}
    packages = toml(path).get("package")
    require(isinstance(packages, list) and packages, f"missing package inventory in {path}")
    for package in packages:
        name = table(package, str(path)).get("name")
        version = package.get("version")
        require(isinstance(name, str) and isinstance(version, str), f"invalid package in {path}")
        if "source" in package:
            require(package["source"] == REGISTRY and name not in expected and not _private(name),
                    f"{path} invalid package source for {name}")
        else:
            require(name in expected and name not in locked and "checksum" not in package,
                    f"{path} unexpected or duplicate local package {name}")
            locked[name] = version
    require(set(locked) == expected, f"{path} missing packages {sorted(expected - set(locked))}")
    for lib in LIBRARIES:
        versions = {v for k, v in locked.items() if SHARED.get(k) == lib}
        require(len(versions) <= 1,
                f"{path} inconsistent {lib} versions {sorted(versions)}")
        for value in versions:
            version_parts(value)
    return locked


def _workspace_version(doc, where):
    if "workspace" in doc:
        version = table(table(doc["workspace"], where).get("package"), where).get("version")
    else:
        version = table(doc.get("package"), where).get("version")
    version_parts(version)
    return version


def _dependency_tables(doc):
    for target, block in [(None, doc), *table(doc.get("target", {}), "target").items()]:
        table(block, f"target {target}")
        require(not ({"dev_dependencies", "build_dependencies"} & block.keys()),
                "use canonical Cargo dependency tables")
        for key, kind in KINDS.items():
            for alias, spec in table(block.get(key, {}), key).items():
                yield kind, target, alias, spec


class _Workspace:
    """The reviewed inventory, lock and manifest declarations for one resolution."""

    def __init__(self, root, product, *, harness=False):
        self.product = product
        self.policy = policy = POLICY[product]
        self.root = root / "fixtures/consumer-harness" if harness else root
        self.harness = harness
        self.manifest = doc = toml(self.root / "Cargo.toml")
        self.members = policy["members"]
        self.expected = _edges(policy)
        if harness:
            self.members = policy["harness"]["members"]
        self.paths = {k: self.root / v for k, v in self.members.items()}
        shared = {k[3] for k in self.expected} | set(policy.get("transitive", []))
        if harness:
            shared = set(policy["members"]) - set(policy["harness"]["exclude"])
        for name in shared:
            lib = SHARED[name]
            lib_root = root if harness else root.parent / lib
            self.paths[name] = lib_root / POLICY[lib]["members"][name]
        owner = policy.get("fork_owner", product)
        base = root if owner == product else root.parent / owner
        self.forks = {name: base / "third_party" / name for name in policy.get("forks", [])}
        self.paths.update(self.forks)
        self.lock = _lock(self.root / "Cargo.lock", set(self.paths))
        self.declared = {}
        self.version = None if harness else _workspace_version(doc, product)
        self.workspace = workspace = table(doc.get("workspace", {}), product)
        if harness or policy["workspace"]:
            members = list(self.members.values())
            require(workspace.get("members") == members and
                    workspace.get("default-members", members) == members,
                    f"{product} workspace member inventory mismatch")
        else:
            require("workspace" not in doc, f"{product} cannot override the workspace")
        if "." not in self.members.values():
            require("package" not in doc and not any(_dependency_tables(doc)),
                    f"unexpected root package or dependency in {product}")
        self._redirects(self.root, doc)
        self.inherited = table(workspace.get("dependencies", {}), "workspace.dependencies")
        self.used = set()
        for alias, spec in self.inherited.items():
            self._dependency(self.root, alias, spec)
        for name, rel in self.members.items():
            self._member(name, self.root / rel)
        if policy["siblings"]:
            require(not {k for k in self.inherited if _private(k)} - self.used,
                    "unused shared workspace dependency")
            _compare(self.declared, self.expected, f"{product} direct dependencies and features")

    def _redirects(self, directory, doc):
        require("replace" not in doc, f"Cargo replacements forbidden in {directory}")
        if directory == self.root and self.forks:
            patches = {name: {"path": _relative(directory, dest)} for name, dest in self.forks.items()}
            require(doc.get("patch") == {"crates-io": patches},
                    f"expected only approved patches at {directory}")
        else:
            require("patch" not in doc, f"Cargo patch overrides forbidden at {directory}")

    def _dependency(self, directory, alias, spec):
        if isinstance(spec, str):
            require(not _private(alias), f"{alias} requires a canonical sibling path")
            return None
        table(spec, alias)
        name = spec.get("package", alias)
        require(isinstance(name, str), f"invalid dependency alias {alias}")
        require(not (spec.keys() & {"git", "branch", "rev", "tag", "registry", "registry-index", "base"}),
                f"forbidden source selector for {alias}")
        if not _private(alias) and not _private(name):
            require("path" not in spec, f"undeclared path dependency {alias}")
            return None
        require(name == alias and name in SHARED and name in self.paths and
                set(spec) in ({"path", "version"}, {"path", "version", "features"}),
                f"unexpected shared dependency or selector for {alias}")
        expected = _relative(directory, self.paths[name])
        require(spec["path"] == expected and spec["version"] == "=" + self.lock[name],
                f"{alias} expected path {expected!r} version ={self.lock[name]} at {directory}")
        features = spec.get("features", [])
        require(isinstance(features, list) and all(isinstance(f, str) for f in features),
                f"invalid features for {alias}")
        return features

    def _member(self, member, directory):
        require(directory.resolve() == directory, f"noncanonical member {directory}")
        doc = toml(directory / "Cargo.toml")
        pkg = table(doc.get("package"), member)
        require(pkg.get("name") == member and "workspace" not in pkg, f"expected package {member}")
        if directory != self.root:
            require("workspace" not in doc, f"nested workspace {directory}")
            self._redirects(directory, doc)
        for key, expected in (("publish", False), ("version", self.version)):
            value = pkg.get(key)
            if isinstance(value, dict):
                require(set(value) == {"workspace"} and value["workspace"] is True,
                        f"invalid inheritance for {member}.{key}")
                value = table(self.workspace.get("package"), member).get(key)
            if key == "publish":
                require(value is False, f"{member} must set publish = false")
            else:
                require(value == self.lock[member] and (self.harness or value == expected),
                        f"{member} version disagrees with workspace or lock")
        for kind, target, alias, spec in _dependency_tables(doc):
            origin = directory
            if isinstance(spec, dict) and "workspace" in spec:
                require(spec["workspace"] is True and alias in self.inherited and
                        not (spec.keys() - {"workspace", "features", "default-features", "optional"}),
                        f"invalid workspace dependency {alias}")
                source = self.inherited[alias]
                if _private(alias):
                    self.used.add(alias)
                    require(set(spec) <= {"workspace", "features"} and
                            isinstance(spec.get("features", []), list), f"invalid selectors for {alias}")
                    source = dict(source, features=source.get("features", []) + spec.get("features", []))
                spec, origin = source, self.root
            features = self._dependency(origin, alias, spec)
            if features is not None:
                self.declared[member, kind, target, alias] = features

    def check_paths(self):
        """Resolve siblings only during full validation, never on the schema path."""
        for name, directory in self.paths.items():
            require(directory.is_dir() and directory.resolve() == directory,
                    f"expected canonical directory for {name}: {directory}")
            if name in self.forks:
                doc = toml(directory / "Cargo.toml")
                pkg = table(doc.get("package"), name)
                require(pkg.get("name") == name and pkg.get("version") == self.lock[name],
                        f"fork identity differs for {name}")
                self._redirects(directory, doc)
                for _, _, alias, spec in _dependency_tables(doc):
                    require(self._dependency(directory, alias, spec) is None,
                            f"unexpected shared dependency in {name}")
            elif name not in self.members:
                lib = SHARED[name]
                lib_root = self.root.parent.parent if self.harness else self.root.parent / lib
                version = _workspace_version(toml(lib_root / "Cargo.toml"), lib)
                require(self.lock[name] == version,
                        f"{name} expected {lib} workspace version {version}, observed {self.lock[name]}")


def _workspaces(root, product):
    root = _root(root)
    require(product in POLICY, f"unknown product {product!r}")
    path = root / ".cargo/config.toml"
    config = POLICY[product]["cargo_config"]
    require(os.path.lexists(path) == (config is not None),
            f"{product} .cargo/config.toml presence differs from policy")
    if config is not None:
        actual = toml(path)
        require(actual == config and all(item["force"] is True for item in actual["env"].values()),
                f"{product} .cargo/config.toml differs from policy")
    workspaces = [_Workspace(root, product)]
    if "harness" in POLICY[product]:
        workspaces.append(_Workspace(root, product, harness=True))
    return workspaces


def verify_schema(root, product):
    """Check a product's local files without Git, sibling access or Cargo."""
    pins = read_pins(root, product)
    _workspaces(root, product)
    return pins


def _check_metadata(ws, data, mode, registry):
    """Check Cargo's package origins, workspace membership and resolved edges."""
    require(Path(data["workspace_root"]).resolve() == ws.root, "unexpected Cargo workspace root")
    ids = {pkg["id"]: pkg for pkg in data["packages"]}
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    require(len(ids) == len(data["packages"]) and len(nodes) == len(data["resolve"]["nodes"])
            and ids.keys() == nodes.keys(), "duplicate or missing Cargo metadata nodes")
    local = {}
    for key, pkg in ids.items():
        name = pkg["name"]
        manifest = Path(pkg["manifest_path"])
        if pkg["source"] is not None:
            require(pkg["source"] == REGISTRY and not _private(name) and name not in ws.lock
                    and manifest.resolve().is_relative_to(registry),
                    f"unapproved resolved source for {name}")
            continue
        require(name in ws.paths and name not in local and pkg["version"] == ws.lock[name],
                f"unexpected, duplicate or mismatched path package {name}")
        require(manifest == ws.paths[name] / "Cargo.toml" and manifest.resolve() == manifest,
                f"{name} expected {ws.paths[name]}, observed {manifest}")
        for target in pkg["targets"]:
            require(Path(target["src_path"]).resolve().is_relative_to(ws.paths[name]),
                    f"{name} target escapes its package")
        local[name] = key
    require(local.keys() == ws.paths.keys(), f"missing local packages {sorted(ws.paths.keys()-local.keys())}")
    members = {local[k] for k in ws.members}
    require(set(data["workspace_members"]) == members and set(data["workspace_default_members"]) == members,
            "resolved workspace members differ from policy")

    features = {k: nodes[v]["features"] for k, v in local.items() if nodes[v]["features"]}
    expected = dict(ws.policy.get("resolved_features", {}))
    if mode == "--all-features" and not ws.harness:
        expected.update(ws.policy.get("all_features", {}))
    _compare(features, expected, f"resolved features ({mode or 'default'})")

    direct = {}
    platform = {crate: edge for lib in LIBRARIES
                for crate, edge in POLICY[lib].get("platform_edges", {}).items()
                if edge["from"] in local}
    special = {crate: [] for crate in platform}
    for key, node in nodes.items():
        owner = ids[key]["name"]
        for dep in node["deps"]:
            name = ids[dep["pkg"]]["name"]
            if name not in SHARED:
                continue
            require(owner in local and dep["name"] == name.replace("-", "_"),
                    f"unexpected dependency on {name} from {owner}")
            for use in dep["dep_kinds"]:
                kind, target = use["kind"], use["target"]
                matching = [d for d in ids[key]["dependencies"] if d["name"] == name
                            and (d["kind"], d["target"]) == (kind, target)]
                require(len(matching) == 1, f"ambiguous resolved edge {owner} -> {name}")
                edge = matching[0]
                require(edge["source"] is None and edge.get("path") == str(ws.paths[name])
                        and edge["req"] == "=" + ws.lock[name] and edge["rename"] is None
                        and not edge["optional"] and edge["uses_default_features"],
                        f"unexpected resolved edge {owner} -> {name}")
                if name in special:
                    special[name].append((owner, kind, target))
                if owner in ws.members:
                    direct[owner, kind, target, name] = edge["features"]
    _compare(direct, ws.declared, "resolved shared dependencies")
    for crate, edge in platform.items():
        require(special[crate] == [(edge["from"], None, edge["target"])],
                f"missing or unexpected platform dependency on {crate}")


def _check_production(ws, env):
    # Metadata includes development edges. Check the production feature graph
    # separately so a dev feature cannot slip into a normal or build edge.
    wanted = {n for n in ws.paths if n in SHARED and
              not n.endswith(("-conformance", "-windows"))}
    for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"):
        args = ["cargo", "tree", "--locked", "--offline", "--workspace", "--target", target,
                "--edges", "normal,build", "--prefix", "none", "--format", "{p}\t{f}"]
        seen = set()
        for line in _run(ws.root, args, env).decode().splitlines():
            name = line.split(" ", 1)[0]
            if name in SHARED:
                _, tab, features = line.removesuffix(" (*)").rpartition("\t")
                expected = POLICY[SHARED[name]].get("production_features", {}).get(name, "")
                require(tab and features == expected,
                        f"{target} unexpected production features on {name}: {features!r}")
                seen.add(name)
        require(seen == wanted,
                f"{target} production package mismatch {sorted(wanted ^ seen)}")


def verify_cargo(root, product, *, offline=False, metadata_out=None):
    """Check locked resolutions. Never accept caller-supplied metadata as input."""
    root = _root(root)
    workspaces = _workspaces(root, product)
    # Check even inherited/unused sibling manifest selectors before invoking Cargo.
    for lib in POLICY[product]["siblings"]:
        _workspaces(root.parent / lib, lib)
    default = None
    for ws in workspaces:
        ws.check_paths()
        env = cargo_env(ws.root)
        _toolchain(root, ws.root, env)
        registry = Path(env.get("CARGO_HOME", Path.home() / ".cargo")).resolve() / "registry/src"
        for mode in ("", "--all-features", "--no-default-features"):
            args = ["cargo", "metadata", "--format-version", "1", "--locked"]
            if offline or mode:
                args.append("--offline")
            if mode:
                args.append(mode)
            data = json.loads(_run(ws.root, args, env))
            _check_metadata(ws, data, mode, registry)
            if not mode and not ws.harness:
                default = data
        if ws.policy["siblings"]:
            _check_production(ws, env)
    if metadata_out is not None:
        metadata_out.clear()
        metadata_out.update(default)


def verify(root, product, *, independent=False, offline=False, metadata_out=None):
    """Perform both checks. metadata_out receives the verified default graph."""
    identities = verify_sources(root, product, independent=independent)
    root = _root(root)
    for name in identities:
        _check_manifest_paths(root if name == product else root.parent / name, name)
    verify_cargo(root, product, offline=offline, metadata_out=metadata_out)
    return identities


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--product", choices=REPOSITORIES, required=True)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--offline", action="store_true", help="require a preprovisioned Cargo registry")
    parser.add_argument("--independent", action="store_true", help="require complete independent Git roots")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--schema-only", action="store_true", help="check local declarations only")
    mode.add_argument("--sources-only", action="store_true", help="verify Git and pins without Cargo")
    args = parser.parse_args()
    if args.schema_only and args.independent:
        parser.error("--schema-only does not verify Git independence")
    try:
        storage = "independent Git" if args.independent else "Git with linked worktrees allowed"
        if args.schema_only:
            identities = verify_schema(args.root, args.product)
            scope = "local schema only, no Git or Cargo resolution"
        elif args.sources_only:
            identities = verify_sources(args.root, args.product, independent=args.independent)
            scope = f"pins and {storage} only, no Cargo resolution"
        else:
            identities = verify(args.root, args.product, independent=args.independent, offline=args.offline)
            scope = f"{storage} and locked Cargo resolution"
    except (VerificationError, OSError, ValueError) as e:
        print(f"verification failed: {e}", file=sys.stderr)
        return 1
    print(f"verified {args.product} ({scope})", file=sys.stderr)
    print(json.dumps(identities, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
