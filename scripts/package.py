"""Build a native Gateway distribution from a fresh, pinned source pair."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BINARIES = ("aw-gateway", "aw-container-agent", "aw-container-bootstrap", "aw-ssh-command-filter")
ASSETS = (
    "assets", "docs", "examples", "README.md", "CHANGELOG.md", "DEPENDENCIES.toml",
    "aw-gateway.sample.toml", "aw-gateway.modal.sample.toml", "container-agent.sample.toml",
    "modal-helper/README.md", "modal-helper/DEPENDENCIES.md", "modal-helper/requirements.lock",
    "smoke/README.md", "smoke/SCENARIOS.md", "scripts/test-modal-live.py",
)


def run(*args):
    subprocess.run(args, cwd=ROOT, check=True)


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def stage(directory, revision, archive, wheels):
    # The verifier requires output-free sources, so no previous binaries or
    # incidental untracked files can be included.
    (directory / "bin").mkdir()
    for name in BINARIES:
        shutil.copy(ROOT / "target/release" / name, directory / "bin" / name)
    entries = git("ls-tree", "-rz", revision, "--", *ASSETS)
    for item in entries.rstrip(b"\0").split(b"\0"):
        fields, name = item.split(b"\t", 1)
        mode, _, oid = fields.split()
        if mode not in (b"100644", b"100755"):
            raise ValueError(f"unexpected asset type for {name!r}")
        path = directory / name.decode()
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(git("cat-file", "blob", oid.decode()))
        path.chmod(int(mode, 8) & 0o777)
    for option in ("--write", "--check"):
        run(sys.executable, "-IB", "scripts/release-tools/notices.py",
            "--product", "aw-gateway", option, directory)
    if archive:
        prefix = directory / "lib/aw-gateway/modal"
        prefix.parent.mkdir(parents=True)
        run(sys.executable, "-IB", "modal-helper/install.py", "--prefix", prefix,
            "--runtime-archive", archive, *(["--wheelhouse", wheels] if wheels else []))
    info = {
        "commit": revision,
        "platform": f"{platform.system().lower()}-{platform.machine()}",
        "modal": bool(archive),
    }
    (directory / "BUILD-INFO.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf8")


def seal(directory):
    # Standalone helper installs are private. A distribution may be installed
    # by root and run by a different account. Keep executables and data distinct.
    hashes = []
    for path in sorted(directory.rglob("*")):
        if path.is_symlink():
            raise ValueError(f"unexpected link in distribution: {path}")
        if path.is_dir():
            path.chmod(0o755)
        elif path.is_file():
            path.chmod(0o755 if path.stat().st_mode & 0o111 else 0o644)
            hashes.append(f"{sha256(path)}  {path.relative_to(directory)}\n")
        else:
            raise ValueError(f"unexpected entry in distribution: {path}")
    checksums = directory / "SHA256SUMS"
    checksums.write_text("".join(hashes), encoding="utf8")
    checksums.chmod(0o644)
    directory.chmod(0o755)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("output", type=Path, help="new directory outside the source pair")
    parser.add_argument("--modal-runtime", type=Path, help="pinned full CPython archive for this host")
    parser.add_argument("--wheelhouse", type=Path, help="install Modal wheels offline")
    args = parser.parse_args()
    if args.wheelhouse and not args.modal_runtime:
        parser.error("--wheelhouse requires --modal-runtime")
    if args.modal_runtime and sys.version_info < (3, 14):
        parser.error("bundling Python requires Python 3.14+ with zstd")
    archive = args.modal_runtime.resolve(strict=True) if args.modal_runtime else None
    wheels = args.wheelhouse.resolve(strict=True) if args.wheelhouse else None
    output = args.output.parent.resolve(strict=True) / args.output.name
    if os.path.lexists(output) or any(output.is_relative_to(path)
                                      for path in (ROOT, ROOT.parent / "access-runtime")):
        parser.error("use a new output directory outside the source pair")
    revision = git("rev-parse", "HEAD").decode().strip()
    run("scripts/check-access-runtime-pin.sh")
    run("cargo", "fetch", "--locked")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        directory = Path(tmp) / "stage"
        directory.mkdir()
        stage(directory, revision, archive, wheels)
        seal(directory)
        # Qualify after relocation, while still private. No VM or credentials.
        moved = directory.rename(Path(tmp) / "moved package")
        run(sys.executable, "-IB", "scripts/test-package.py", moved,
            *(["--modal"] if archive else []))
        if os.path.lexists(output):
            raise FileExistsError(output)
        moved.rename(output)
    print(output)


if __name__ == "__main__":
    main()
