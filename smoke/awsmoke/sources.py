"""Prepare a private, disposable pair of committed inputs for smoke builds."""

from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from typing import Iterator

from .command import check


@dataclass(frozen=True)
class BuildSources:
    root: Path
    gateway_commit: str

    @property
    def gateway(self) -> Path:
        return self.root / "aw-gateway"


def git(directory: Path, *args: str) -> str:
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env.update(
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
        GIT_OPTIONAL_LOCKS="0",
        GIT_NO_REPLACE_OBJECTS="1",
        GIT_NO_LAZY_FETCH="1",
        GIT_ALLOW_PROTOCOL="file",
    )
    return subprocess.check_output(
        ["git", "-c", "core.fsmonitor=false", "-c", f"core.hooksPath={os.devnull}",
         "-c", "core.logAllRefUpdates=false", *args],
        cwd=directory,
        env=env,
        stdin=subprocess.DEVNULL,
        text=True,
        timeout=120,
    ).strip()


def stage_repository(source: Path, destination: Path) -> str:
    if source.is_symlink() or not source.is_dir():
        raise ValueError(f"missing real checkout directory: {source}")
    metadata = source / ".git"
    if metadata.is_symlink() or not (metadata.is_dir() or metadata.is_file()):
        raise ValueError(f"missing Git metadata: {source}")
    if Path(git(source, "rev-parse", "--show-toplevel")).resolve() != source:
        raise ValueError(f"expected a Git root at {source}")
    if git(source, "rev-parse", "--is-shallow-repository") != "false":
        raise ValueError(f"smoke builds need complete history: {source}")
    if git(source, "status", "--porcelain", "--untracked-files=all"):
        raise ValueError(f"commit or remove local changes before the smoke build: {source}")
    commit = git(source, "rev-parse", "--verify", "HEAD^{commit}")

    # Transfer only the selected local commit and ancestry. No source remotes,
    # worktree pointers, ignored build outputs or controller inventory travel.
    destination.mkdir()
    git(destination, "init", "--quiet", "--template=")
    git(destination, "fetch", "--quiet", "--no-tags", "--no-write-fetch-head",
        "--no-recurse-submodules", "--no-auto-maintenance", source.as_uri(), commit)
    git(destination, "checkout", "--quiet", "--detach", commit)
    return commit


@contextmanager
def staged_sources(repo_root: Path) -> Iterator[BuildSources]:
    """Verify pristine siblings before any compilation or transfer to a build host."""
    with TemporaryDirectory(prefix="aw-smoke-sources.") as directory:
        root = Path(directory).resolve()
        commit = stage_repository(repo_root, root / "aw-gateway")
        stage_repository(repo_root.parent / "access-runtime", root / "access-runtime")
        sources = BuildSources(root, commit)
        check(
            [sys.executable, "-I", "-B", "scripts/release-tools/verify.py",
             "--product", "aw-gateway", "--independent"],
            cwd=sources.gateway,
            timeout=1200,
        )
        yield sources
