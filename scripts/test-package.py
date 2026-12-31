"""Check a native package offline, including discovery through the Gateway CLI."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check_files(directory):
    checksums = directory / "SHA256SUMS"
    expected = []
    for path in sorted([directory, *directory.rglob("*")]):
        mode = path.lstat().st_mode
        require(stat.S_ISDIR(mode) or stat.S_ISREG(mode), f"unexpected entry {path}")
        wanted = 0o755 if stat.S_ISDIR(mode) or mode & 0o111 else 0o644
        require(stat.S_IMODE(mode) == wanted, f"wrong mode on {path}")
        if stat.S_ISREG(mode) and path != checksums:
            with path.open("rb") as f:
                digest = hashlib.file_digest(f, "sha256").hexdigest()
            expected.append(f"{digest}  {path.relative_to(directory)}\n")
    require(checksums.read_text(encoding="utf8") == "".join(expected), "package contents changed")


def qualify(directory, modal, scratch):
    gateway = scratch / "aw-gateway"
    gateway.symlink_to(directory / "bin/aw-gateway")
    env = dict(HOME=str(scratch), PATH="/usr/bin:/bin", LANG="C.UTF-8",
               AW_GATEWAY_STATE_HOME=str(scratch / "state"),
               AW_GATEWAY_CONFIG_HOME=str(scratch / "config"))
    options = dict(env=env, cwd="/", timeout=60)
    for sample in ("aw-gateway", "aw-gateway.modal", "container-agent"):
        binary = directory / "bin/aw-container-agent" if sample == "container-agent" else gateway
        subprocess.run([binary, "--config", directory / f"{sample}.sample.toml", "config", "validate"],
                       check=True, **options)

    for name in ("aw-container-bootstrap", "aw-ssh-command-filter"):
        subprocess.run([directory / "bin" / name, "--help"], check=True,
                       stdout=subprocess.DEVNULL, **options)

    bundle = directory / "lib/aw-gateway/modal"
    require(bundle.exists() == modal, "incorrect package variant")
    if modal:
        python = bundle / "python/install/bin/python3.12"
        subprocess.run([python, "-IB", ROOT / "modal-helper/test_installed.py",
                        "--prefix", bundle, "--bundled"], check=True, **options)

    # The empty profile must be refused by the helper before any SDK RPC.
    # The ordinary build must fail locally without trying a helper on PATH.
    profile = scratch / "empty.toml"
    profile.touch(mode=0o600)
    config = scratch / "fixture.toml"
    source = (directory / "aw-gateway.modal.sample.toml").read_text(encoding="utf8")
    placeholder = '"/var/lib/aw-builder/private/modal.toml"'
    require(source.count(placeholder) == 1, "unexpected sample profile path")
    config.write_text(source.replace(placeholder, json.dumps(str(profile), ensure_ascii=False)),
                      encoding="utf8")
    command = [gateway, "--config", config]
    result = subprocess.run([*command, "up", "builder", "--session-id", "offline", "--json"],
                            capture_output=True, **options)
    reason = "configuration" if modal else "helper_missing"
    require(result.returncode == 1 and json.loads(result.stdout)["reason"] == reason,
            f"expected {reason} from preflight, got {result.stderr!r}")
    if modal:
        result = subprocess.run([*command, "cp", bundle / "bin/main.py", "builder:/work/script",
                                 "--session-id", "offline"], capture_output=True, **options)
        require(result.returncode != 0 and b"overlaps controller" in result.stderr,
                "bundle path was not protected")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--modal", action="store_true")
    args = parser.parse_args()
    package = args.directory.resolve(strict=True)
    check_files(package)
    with tempfile.TemporaryDirectory() as tmp:
        qualify(package, args.modal, Path(tmp).resolve())
    check_files(package)
    print("Native package passed offline checks")
