"""Install the optional Modal helper into a new, trusted absolute prefix."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile


SOURCE = Path(__file__).resolve().parent
LOCK = SOURCE / "requirements.lock"

# Skip site.py, .pth files and PYTHON* overrides. The standard library comes
# from the exact interpreter used to install, the SDK from this prefix only.
LAUNCHER = """\
import sys
from pathlib import Path

lib = Path(__file__).resolve().parents[1] / "lib"
sys.path.extend([str(lib), str(lib / "wheels")])
from aw_modal_helper import main

sys.exit(main())
"""


# Astral python-build-standalone, CPython 3.12.16+20261215 pgo+lto-full.
# The full archives include license texts for the linked libraries.
RUNTIMES = {
    ("Linux", "x86_64"): ("x86_64-unknown-linux-gnu",
        "eff872bb6a82e410bc3299ebde0ab017db93baace8635215644c27ed1a9c5cdf"),
    ("Linux", "aarch64"): ("aarch64-unknown-linux-gnu",
        "a998c6e1aa5032e26f6789e86b39bb51ffd1ea1421b0fc07bd01b0797e9fe6a7"),
    ("Darwin", "arm64"): ("aarch64-apple-darwin",
        "048c169011966390a1532ff083434b22a8e2fbbf8d70d8a315f4ed1b65152ba2"),
}


def runtime_file(member, destination):
    # The helper only runs the versioned interpreter. Leave out CLI tools,
    # symlinks, headers, static libraries and third-party site packages.
    name = member.name
    if not member.isfile() or set(Path(name).parts) & {
            "test", "tests", "__pycache__", "site-packages", "pkgconfig",
            "idlelib", "tkinter", "turtledemo", "turtle", "dbm",
    }:
        return None
    if Path(name).name.startswith(("_dbm.", "_tkinter.", "libtcl", "libtk")):
        return None
    if (name in ("python/PYTHON.json", "python/install/bin/python3.12")
            or name.startswith("python/licenses/")
            or (name.startswith("python/install/lib/python3.12/") and not name.endswith(".a"))
            or (Path(name).parent == Path("python/install/lib") and not name.endswith(".a"))):
        return tarfile.data_filter(member, destination)
    return None


def unpack_runtime(archive, prefix):
    expected = RUNTIMES.get((platform.system(), platform.machine()))
    if not expected:
        raise SystemExit("No packaged Modal runtime for this platform.")
    triple, checksum = expected
    # Hash the same private copy that we extract. The input can be on shared storage.
    with archive.open("rb") as original, tempfile.TemporaryFile() as source:
        shutil.copyfileobj(original, source)
        source.seek(0)
        if hashlib.file_digest(source, "sha256").hexdigest() != checksum:
            raise SystemExit("Incorrect Modal Python archive for this platform or checksum mismatch.")
        source.seek(0)
        with tarfile.open(fileobj=source, mode="r|zst") as bundle:
            bundle.extractall(prefix, filter=runtime_file)
    root = prefix / "python"
    info = json.loads((root / "PYTHON.json").read_bytes())
    if (info["target_triple"] != triple or info["python_version"] != "3.12.16"
            or info["python_exe"] != "install/bin/python3.12"):
        raise SystemExit("Unexpected Python runtime metadata.")
    notices = {info["license_path"]}
    for group in info["build_info"]["extensions"].values():
        for module in group:
            notices.update(module.get("license_paths", []))
    if not all((root / name).is_file() for name in notices):
        raise SystemExit("Missing Python runtime license.")
    interpreter = root / info["python_exe"]
    if platform.system() == "Linux":
        # Full archives include debug information. Preserve the native macOS
        # binaries as shipped so their signatures stay intact.
        lib = root / "install/lib"
        subprocess.run(["strip", "--strip-debug", interpreter, *lib.glob("libpython*.so*"),
                        *(lib / "python3.12/lib-dynload").glob("*.so")], check=True)
    return interpreter


def install(prefix, wheelhouse, runtime):
    if not prefix.is_absolute() or prefix != prefix.resolve():
        raise SystemExit("Use an absolute canonical installation prefix.")
    if wheelhouse and not wheelhouse.is_dir():
        raise SystemExit("Wheelhouse must be an existing directory.")

    # Never overwrite or remove an existing installation. Publish the
    # executable last so a failed install cannot be mistaken for a usable one.
    prefix.mkdir(mode=0o700)
    try:
        if runtime:
            interpreter = unpack_runtime(runtime, prefix)
            # Gateway executes the private interpreter with -IBS directly.
            # A shell trampoline adds ambient variables to the strict protocol.
            launcher = LAUNCHER
        else:
            interpreter = Path(sys.executable).resolve()
            shebang = f"#!{interpreter} -IBS\n"
            if any(c.isspace() for c in str(interpreter)) or len(os.fsencode(shebang)) > 255:
                raise SystemExit("Install from a shorter, whitespace-free interpreter path.")
            launcher = shebang + LAUNCHER
        lib = prefix / "lib"
        wheels = lib / "wheels"
        with tempfile.TemporaryDirectory() as temporary:
            subprocess.run([interpreter, "-IB", "-m", "venv", temporary], check=True)
            pip = Path(temporary) / "bin" / "python"
            sources = ["--no-index", "--find-links", str(wheelhouse.resolve())] if wheelhouse else []
            subprocess.run(
                [
                    pip, "-I", "-B", "-m", "pip", "--isolated", "--disable-pip-version-check",
                    "--no-cache-dir", "install", "--only-binary=:all:", "--require-hashes",
                    "--no-compile", "--target", wheels, *sources, "-r", LOCK,
                ],
                env={**os.environ, "PIP_CONFIG_FILE": os.devnull},
                check=True,
            )
        # Do not distribute unrelated CLI entry points from installed wheels.
        if (wheels / "bin").exists():
            shutil.rmtree(wheels / "bin")
        package = lib / "aw_modal_helper"
        package.mkdir()
        for module in (SOURCE / package.name).glob("*.py"):
            shutil.copyfile(module, package / module.name)
        for path in (LOCK, SOURCE / "DEPENDENCIES.md", SOURCE.parent / "LICENSE"):
            shutil.copyfile(path, prefix / path.name)

        if runtime:
            # ensurepip can write bytecode with staging paths while creating the venv.
            stdlib = prefix / "python/install/lib/python3.12"
            shutil.rmtree(stdlib / "ensurepip")
            for cache in list(stdlib.rglob("__pycache__")):
                shutil.rmtree(cache)
            # Every operation starts a fresh interpreter. Read-only, hash-checked
            # bytecode avoids recompiling the SDK and survives timestamp changes.
            # Keep private build paths out of code objects.
            subprocess.run([interpreter, "-IBS", "-m", "compileall", "-q",
                            "--invalidation-mode", "checked-hash", "-s", prefix,
                            "-p", "/aw-gateway/modal", stdlib, lib], check=True)

        # Check actual imports in an isolated interpreter with no profile.
        subprocess.run(
            [
                interpreter, "-IBS", "-c",
                "import sys; sys.path.extend(sys.argv[1:]); "
                "import modal, python_socks.async_.asyncio, aiohttp_socks; "
                "from aw_modal_helper import main, SDK_VERSION; "
                "from importlib.metadata import version; "
                "sys.exit(version('modal') != SDK_VERSION)",
                lib, wheels,
            ],
            env={"HOME": "/", "MODAL_CONFIG_PATH": str(prefix / "no-profile")},
            cwd="/",
            check=True,
        )
        program = prefix / "bin" / ("main.py" if runtime else "aw-modal-helper")
        program.parent.mkdir()
        program.write_text(launcher, encoding="utf-8")
        program.chmod(0o600 if runtime else 0o700)
        print(program)
    except BaseException:
        shutil.rmtree(prefix)
        raise


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, required=True)
    parser.add_argument("--wheelhouse", type=Path, help="Local locked wheels. No index access.")
    parser.add_argument("--runtime-archive", type=Path, help="bundle the pinned CPython runtime")
    args = parser.parse_args()
    if args.runtime_archive:
        if sys.version_info < (3, 14):
            parser.error("building a bundled runtime requires Python 3.14+ with zstd")
    elif sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12):
        parser.error("installing without a runtime archive requires CPython 3.12")
    install(args.prefix, args.wheelhouse, args.runtime_archive)
