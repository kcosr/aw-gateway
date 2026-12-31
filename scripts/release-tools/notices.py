#!/usr/bin/env python3
"""Collect dependency license texts offline and verify a package byte for byte.

Use after source verification, Cargo cache provisioning and any npm ci step.
Run without --write or --check to validate the inputs without writing files.
"""

import argparse
import base64
from hashlib import sha256, sha512
import io
import json
import os
from pathlib import Path
import re
import sys
import tarfile
import tomllib

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import verify
from versions import read_json, regular, require

SUPPORT = Path(__file__).resolve().with_name("notices")
WEB = {name for name, rule in verify.POLICY.items() if rule["notices"]["web"]}
# Include the generators whose runtime helpers can be embedded in a production bundle.
GENERATORS = {"@vitejs/plugin-react", "@babel/core", "@babel/helpers", "esbuild", "rollup", "vite"}
TEXT = re.compile(
    r"(?:UNLICENSE|LICEN[CS]E|COPYRIGHT|COPYING|NOTICES?|PATENTS)(?:[._ -].*)?|AUTHORS", re.I)
PACKAGE_PATH = re.compile(
    r"(?:node_modules/(?:@[\w.-]+/)?[\w-][\w.-]*(?:/|$))*")


def digest(data):
    return sha256(data).hexdigest()


def source_notices(root, name):
    files = {f: regular(root, f).read_bytes() for f in ("LICENSE", "THIRD_PARTY_NOTICES")}
    rule = verify.POLICY[name]["notices"]
    require(digest(files["LICENSE"]) == rule["license_sha256"],
            f"unexpected {name} LICENSE, review attribution and complete text")
    data = files["THIRD_PARTY_NOTICES"]
    notes = data.decode()
    for marker in rule["markers"]:
        require(marker in notes, f"{name} THIRD_PARTY_NOTICES lacks {marker}")
    for item in rule["attributions"]:
        start = data.find(item["heading"].encode())
        require(start >= 0 and digest(data[start:start + item["bytes"]]) == item["sha256"],
                f"retain the complete attribution for {name}")
    return files


def supplements():
    """Bind omitted upstream texts to exact distribution versions and checksums."""
    records = json.loads(regular(SUPPORT, "supplements.json").read_bytes())
    result = {}
    for entry in records:
        source = entry["source"]
        data = regular(SUPPORT, entry["file"]).read_bytes()
        require(re.fullmatch(r"https://github\.com/[\w.-]+/[\w.-]+/blob/[a-f0-9]{40}/[\w.-]+", source)
                and digest(data) == entry["sha256"], f"bad upstream text for {source}")
        for package, checksum in entry["packages"].items():
            require(package not in result, f"duplicate supplement for {package}")
            result[package] = (checksum, source, data)
    return result


class Book:
    """Reference identical texts by digest so each complete text appears once."""

    def __init__(self):
        self.index = {}
        self.texts = {}
        self.extra = supplements()

    def add(self, title, files):
        require(title.isprintable() and files and title not in self.index, f"bad entry {title!r}")
        self.index[title] = {}
        for path, data in sorted(files.items()):
            require(path.isprintable() and data.decode().strip() and b"\0" not in data,
                    f"invalid notice for {title} in {path!r}")
            self.texts[digest(data)] = data
            self.index[title][path] = digest(data)

    def dependency(self, package, checksum, license_id, files, location=""):
        require(license_id, f"{package} has no license declaration")
        if package in self.extra:
            expected, url, text = self.extra[package]
            require(checksum == expected, f"review changed upstream release of {package}")
            files = files | {url: text}
        # A nested component's license or a list of authors alone does not cover the
        # parent package. r-efi includes its complete MIT text inside AUTHORS.
        def root_license(path, data):
            return (path.startswith("https://") or
                    ("/" not in path and path.upper().startswith(("LICEN", "COPYING", "UNLICENSE"))) or
                    (path == "AUTHORS" and b"AUTHORS-MIT:" in data))

        require(any(len(data) >= 300 and root_license(path, data) for path, data in files.items()),
                f"missing root license text for {package}")
        self.add(f"{package}  [{license_id}]  {checksum}{location}", files)

    def render(self, product):
        header = [
            f"Dependency licenses for {product}",
            "",
            "Includes all targets and build and test dependencies from Cargo.lock,",
            "plus any production web packages, selected build helpers and bundled assets.",
            "The list includes packages that a particular binary may omit.",
            "Any sibling notices describe that library's own dependency resolution.",
            "Names below refer to the complete texts by SHA-256. See also LICENSE and",
            "THIRD_PARTY_NOTICES for the project's own terms and additional notices.",
        ]
        for title, entries in sorted(self.index.items()):
            header.extend(["", title])
            header.extend(f"  {h}  {path}" for path, h in entries.items())
        chunks = ["\n".join(header).encode()]
        for key, data in sorted(self.texts.items()):
            chunks.extend([f"SHA-256 {key}".encode(), data])
        return b"\n\n".join(chunks) + b"\n"


def archive_files(raw, label, *, crate=None):
    """Read selected bytes from a checksum-verified archive, without extracting it."""
    files = {}
    extra = {"Cargo.toml"} if crate else {"package.json"}
    if crate == "libsqlite3-sys":
        extra.add("sqlite3/sqlite3.h")
    seen = set()
    prefix = None
    total = 0
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r|gz") as archive:
        for member in archive:
            path = member.name
            parts = path.split("/")
            total += member.size
            prefix = prefix or parts[0]
            require(parts[0] == prefix and not {"", ".", ".."}.intersection(parts)
                    and "\\" not in path and path not in seen and path.isprintable()
                    and len(seen) < 50000 and 0 <= member.size and total <= 256 * 1024**2,
                    f"invalid or excessive archive entries for {label}")
            seen.add(path)
            if member.isdir():
                continue
            require(member.isfile() and len(parts) > 1, f"unsupported entry for {label}: {path}")
            relative = "/".join(parts[1:])
            if relative in extra or TEXT.fullmatch(parts[-1]):
                require(member.size <= 4 * 1024**2, f"oversized notice in {label}")
                files[relative] = archive.extractfile(member).read()
    require(extra <= files.keys(), f"missing package files for {label}")
    return files


def crate_notices(book, pkg, checksum, features):
    name, version = pkg["name"], pkg["version"]
    label = f"cargo:{name}@{version}"
    extracted = Path(pkg["manifest_path"]).parent
    # Cargo's registry/src/<index>/<package> and registry/cache/<index> use the same index.
    cache = extracted.parents[2] / "cache"
    relative = Path(extracted.parent.name) / f"{name}-{version}.crate"
    data = regular(cache, relative).read_bytes()
    require(digest(data) == checksum, f"registry checksum mismatch for {label}")
    files = archive_files(data, label, crate=name)
    manifest = tomllib.loads(files.pop("Cargo.toml").decode())["package"]
    require(all(manifest[key] == pkg[key] for key in ("name", "version", "license"))
            and not pkg.get("license_file"), f"review license metadata for {label}")
    if name == "libsqlite3-sys":
        require("bundled" in features and not any("sqlcipher" in f for f in features),
                "review SQLite packaging features")
        header = files.pop("sqlite3/sqlite3.h")
        sqlite = re.search(rb'^#define SQLITE_VERSION\s+"([0-9.]+)"', header, re.M)
        require(sqlite, "missing bundled SQLite version")
        book.add(f"Bundled SQLite {sqlite[1].decode()}  [{label}]", {
            "https://sqlite.org/copyright.html":
                b"SQLite's authors dedicate the deliverable SQLite code to the public domain.\n",
        })
    book.dependency(label, checksum, pkg["license"], files)


def cargo_notices(book, root, product):
    metadata = {}
    verify.verify_cargo(root, product, offline=True, metadata_out=metadata)
    lock = verify.toml(root / "Cargo.lock")["package"]
    checksums = {(p["name"], p["version"], p.get("source")): p.get("checksum") for p in lock}
    packages = metadata["packages"]
    require(len(lock) == len(packages) and checksums.keys() ==
            {(p["name"], p["version"], p["source"]) for p in packages},
            "locked inventory differs from the resolved Cargo graph")
    features = {n["id"]: n["features"] for n in metadata["resolve"]["nodes"]}
    rule = verify.POLICY[product]
    if rule["notices"]["direct_dependencies"]:
        members = set(metadata["workspace_members"])
        external = {edge["pkg"] for node in metadata["resolve"]["nodes"] if node["id"] in members
                    for edge in node["deps"] if edge["pkg"] not in members}
        expected = sorted(f"- {p['name']} {p['version']}, {p['license']}"
                          for p in packages if p["id"] in external)
        notes = regular(root, "THIRD_PARTY_NOTICES").read_text(encoding="utf-8")
        require(expected == [line for line in notes.splitlines() if line.startswith("- ")],
                f"{product} direct notices must match the locked graph in sorted order")
    local = {}
    for pkg in packages:
        name, version, source = pkg["name"], pkg["version"], pkg["source"]
        if source == verify.REGISTRY:
            crate_notices(book, pkg, checksums[name, version, source], features[pkg["id"]])
        elif name in verify.POLICY[product].get("forks", []):
            directory = Path(pkg["manifest_path"]).parent
            data = regular(directory, "LICENSE").read_bytes()
            licenses = verify.POLICY[rule["fork_owner"]]["notices"]["fork_licenses"]
            require(pkg["license"] == "MIT" and digest(data) == licenses[name],
                    f"review license of {name}")
            book.add(f"Patched {name} {version}  [MIT]", {"LICENSE": data})
        else:
            owner = product if pkg["id"] in metadata["workspace_members"] else verify.SHARED[name]
            expected = verify.POLICY[owner]["notices"]["license"]
            require(pkg["license"] == expected, f"review license of {name}")
            local.setdefault(owner, []).append(f"{name}@{version}")
    for sibling in verify.POLICY[product]["siblings"]:
        title = f"{sibling}  " + ", ".join(sorted(local[sibling]))
        book.add(title, source_notices(root.parent / sibling, sibling))
    if product in WEB:
        require(any(p["name"] == "libsqlite3-sys" for p in packages), "missing bundled SQLite")


def web_notices(book, root, cache):
    web = root / "web"
    lock = read_json(regular(web, "package-lock.json"))
    packages = lock["packages"]
    require(lock["lockfileVersion"] == 3 and isinstance(packages, dict) and "" in packages,
            "expected npm lockfile version 3")
    for key, entry in packages.items():
        require(isinstance(entry, dict) and isinstance(entry.get("dev", False), bool)
                and PACKAGE_PATH.fullmatch(key)
                and not key.endswith("/"), f"unexpected npm package path or flags for {key!r}")
    production = {k for k, p in packages.items() if not p.get("dev")}
    selected = production | {f"node_modules/{name}" for name in GENERATORS}
    for key in sorted(selected):
        # Resolve required production edges independently of the lock's dev flags.
        package = read_json(regular(web, Path(key) / "package.json"))
        if key in production:
            required = set(package.get("dependencies", {}))
            required.update(dep for dep in package.get("peerDependencies", {})
                            if not package.get("peerDependenciesMeta", {}).get(dep, {}).get("optional"))
            for dep in required:
                options = ((p / "node_modules" / dep).as_posix()
                           for p in [Path(key), *Path(key).parents])
                nearest = next((path for path in options if path in packages), None)
                require(nearest in production,
                        f"missing production dependency {dep} of {key or 'web'}")
        if not key:
            continue
        entry = packages[key]
        name = key.split("node_modules/")[-1]
        version = entry["version"]
        label = f"npm:{name}@{version}"
        integrity = entry["integrity"]
        algorithm, encoded = integrity.split("-", 1)
        value = base64.b64decode(encoded, validate=True)
        url = f"https://registry.npmjs.org/{name}/-/{name.split('/')[-1]}-{version}.tgz"
        require(algorithm == "sha512" and len(value) == 64 and entry["resolved"] == url,
                f"invalid npm source or integrity for {key}")
        h = value.hex()
        path = Path("_cacache/content-v2/sha512") / h[:2] / h[2:4] / h[4:]
        data = regular(cache, path).read_bytes()
        require(sha512(data).digest() == value, f"npm integrity mismatch for {label}")
        files = archive_files(data, label)
        require(package == json.loads(files.pop("package.json"))
                and (name, version, entry["license"]) ==
                (package["name"], package["version"], package["license"]),
                f"installed metadata differs from verified archive for {label}")
        for filename, body in files.items():
            require(regular(web, Path(key) / filename).read_bytes() == body,
                    f"installed {filename} differs from verified archive for {label}")
        book.dependency(label, integrity, package["license"], files, f"  {key}")


def asset_notices(book, root, product):
    kit = root / "web/src/workbench"
    pin = read_json(regular(kit, "VENDORED.json"))
    require(verify.OID.fullmatch(pin["commit"]), "invalid workbench-ui commit")
    texts = {}
    for relative, expected in pin["files"].items():
        data = regular(kit, relative).read_bytes()
        require(digest(data) == expected, f"workbench-ui digest mismatch for {relative}")
        if TEXT.fullmatch(Path(relative).name):
            texts[relative] = data
    needed = {"LICENSE", "LICENSE-Lucide.txt"} | {
        f"fonts/LICENSE-{font}.txt" for font in ("IBMPlexMono", "IBMPlexSans", "Inter", "JetBrainsMono")
    }
    require(needed <= texts.keys(), "incomplete workbench-ui font or icon notices")
    book.add(f"workbench-ui  {pin['commit']}", texts)
    if verify.POLICY[product]["notices"]["gitleaks_catalog"]:
        catalog = root / "catalog"
        manifest = read_json(regular(catalog, "manifest.json"))
        revision = manifest["upstream_revision"]
        require(verify.OID.fullmatch(revision), "invalid catalog revision")
        (upstream,) = (catalog / "upstream").glob("gitleaks-*")
        inputs = {
            "catalog_sha256": f"{upstream.name}.native.json",
            "source_sha256": f"upstream/{upstream.name}/gitleaks.toml",
            "license_sha256": f"upstream/{upstream.name}/LICENSE",
        }
        for key, path in inputs.items():
            require("sha256:" + digest(regular(catalog, path).read_bytes()) == manifest[key],
                    f"catalog digest mismatch for {path}")
        book.add(f"Gitleaks  {revision}  [MIT]", {"LICENSE": regular(upstream, "LICENSE").read_bytes()})


def collect(root, product, npm_cache):
    files = source_notices(root, product)
    book = Book()
    cargo_notices(book, root, product)
    if product in WEB:
        web_notices(book, root, npm_cache)
        asset_notices(book, root, product)
    files["DEPENDENCY_LICENSES.txt"] = book.render(product)
    return files


def package_files(directory, expected, write):
    require(directory.resolve() == Path(os.path.abspath(directory)), f"noncanonical directory {directory}")
    directory = Path(os.path.abspath(directory))
    if write:
        directory.mkdir(parents=True, exist_ok=True)
        for name in expected:
            require(not os.path.lexists(directory / name), f"refusing to overwrite {name}")
        for name, data in expected.items():
            with (directory / name).open("xb") as out:
                out.write(data)
    for name, data in expected.items():
        path = regular(directory, name)
        require(not (path.stat().st_mode & 0o111) and path.read_bytes() == data,
                f"package differs in {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--product", choices=verify.REPOSITORIES, required=True)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--npm-cache", type=Path, default=os.getenv("npm_config_cache")
                        or os.getenv("NPM_CONFIG_CACHE") or Path.home() / ".npm")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--write", type=Path, help="add all three notice files to a staging directory")
    output.add_argument("--check", type=Path, help="compare all three files in an extracted package")
    args = parser.parse_args()
    try:
        files = collect(args.root.resolve(strict=True), args.product, args.npm_cache.resolve())
        directory = args.write or args.check
        if directory:
            package_files(directory.absolute(), files, bool(args.write))
        print(json.dumps({name: digest(data) for name, data in files.items()}, sort_keys=True))
        return 0
    except (OSError, ValueError, TypeError, KeyError, EOFError, tarfile.TarError,
            verify.VerificationError) as exc:
        print(f"notice check failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
