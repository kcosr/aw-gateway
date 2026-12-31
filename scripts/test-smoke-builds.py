#!/usr/bin/env python3
"""Exercise Git staging, Apple volume layout and the macOS tar stream locally.

Uses synthetic Git repositories, the shipped source verifier, a recording
Cargo stand-in and local shells. No sibling checkouts, daemon or host required.
"""

import json
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / "scripts" / "release-tools"
sys.path.insert(0, str(ROOT / "smoke"))

from awsmoke.command import LocalRunner
from awsmoke.deploy import BINARIES, stage_binaries
from awsmoke.sources import git, staged_sources


def commit(repo: Path, message: str) -> str:
    git(repo, "add", ".")
    git(repo, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "--allow-empty", "--quiet", "-m", message)
    return git(repo, "rev-parse", "HEAD")


class StackSources(unittest.TestCase):
    def test_proxy_uses_its_own_reviewed_policy_only_after_identity_check(self) -> None:
        stack = runpy.run_path(str(ROOT / "smoke/scripts/verify-stack-sources.py"))
        check = stack["proxy_protocols_commit"]
        error = stack["VerificationError"]
        with TemporaryDirectory() as tmp:
            base = Path(tmp).resolve()
            root = base / "proxy"
            protocols = base / "agent-protocols"
            for repo in (root, protocols):
                repo.mkdir()
                git(repo, "init", "--quiet", "--template=")
            protocol_id = commit(protocols, "library")
            pins = {"access-runtime": {"commit": "a" * 40, "tree": "b" * 40},
                    "agent-protocols": stack["git_identity"](protocols)}
            runtime = pins["access-runtime"]
            (root / "DEPENDENCIES.toml").write_text("schema_version = 1\n" + "".join(
                f'[dependencies.{name}]\ncommit = "{pin["commit"]}"\ntree = "{pin["tree"]}"\n'
                for name, pin in pins.items()))
            tool = root / "scripts/release-tools/verify.py"
            tool.parent.mkdir(parents=True)
            tool.write_text("import sys\n"
                            "assert sys.argv[1:] == ['--product', 'acl-proxy', '--schema-only']\n"
                            f"print({json.dumps(pins)!r})\n")
            expected = commit(root, "proxy")
            self.assertEqual(check(root, expected, runtime), protocol_id)
            with self.assertRaisesRegex(error, "revision"):
                check(root, "0" * 40, runtime)
            with self.assertRaisesRegex(error, "pins do not match"):
                check(root, expected, dict(runtime, tree="f" * 40))
            tool.write_text("raise SystemExit(12)")
            with self.assertRaisesRegex(error, "raw contents"):
                check(root, expected, runtime)
            tool.write_text("print('{}')")
            with self.assertRaisesRegex(error, "disagrees"):
                check(root, commit(root, "missing pins"), runtime)
            manifest = root / "DEPENDENCIES.toml"
            good = manifest.read_text()
            (root / "scripts/release-tools/verify.py").write_text("raise SystemExit(13)")
            for invalid in (good.replace(protocol_id, "bad"), good.replace("schema_version = 1", "schema_version = true"),
                            good.replace(pins["agent-protocols"]["tree"], "c" * 40)):
                manifest.write_text(invalid)
                with self.assertRaisesRegex(error, "pins do not match"):
                    check(root, commit(root, "incorrect pins"), runtime)
            manifest.unlink()
            with self.assertRaisesRegex(error, "expected regular file"):
                check(root, commit(root, "missing manifest"), runtime)
            manifest.write_text(good)
            commit(root, "restore pins")
            commit(protocols, "same tree, different commit")
            with self.assertRaisesRegex(error, "pins do not match"):
                check(root, git(root, "rev-parse", "HEAD"), runtime)


class SmokeBuilds(unittest.TestCase):
    def setUp(self) -> None:
        directory = TemporaryDirectory(prefix="gateway helper ")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.aw = self.root / "aw-gateway"
        self.runtime = self.root / "access-runtime"
        self.remote = self.root / "remote"
        self.remote.mkdir()
        self.record = self.root / "record"
        for repo in (self.aw, self.runtime):
            repo.mkdir()
            git(repo, "init", "--quiet", "--template=")
            (repo / ".gitignore").write_text("/target/\n/smoke/inventory.toml\n")
            commit(repo, "ancestor")
            (repo / "target").mkdir()
            (repo / "target" / "stale-output").touch()
        (self.runtime / "lib.rs").touch()
        runtime_id = commit(self.runtime, "runtime")
        tree = git(self.runtime, "rev-parse", "HEAD^{tree}")
        (self.aw / "DEPENDENCIES.toml").write_text(
            f'schema_version = 1\n[dependencies.access-runtime]\ncommit = "{runtime_id}"\ntree = "{tree}"\n'
        )
        (self.aw / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "fixture"\n')
        nested = self.aw / "src/config/target"
        nested.mkdir(parents=True)
        (nested / "source.rs").touch()
        (self.aw / "smoke").mkdir()
        (self.aw / "smoke/inventory.toml").touch()
        verifier = self.aw / "scripts/release-tools/verify.py"
        verifier.parent.mkdir(parents=True)
        # The synthetic repositories have no Cargo graph. Use the real independent
        # Git verifier at both ends, recording the CLI enforced at the build boundary.
        verifier.write_text(f"""
import sys
from pathlib import Path
sys.path.insert(0, {str(TOOLS)!r})
from verify import verify_sources
assert sys.argv[1:] == ['--product', 'aw-gateway', '--independent']
verify_sources(Path.cwd(), 'aw-gateway', independent=True)
assert Path('src/config/target/source.rs').is_file()
assert not Path('smoke/inventory.toml').exists()
with open({str(self.record)!r}, 'a') as stream:
    print('verified', file=stream)
""")
        self.gateway_id = commit(self.aw, "gateway")
        cargo = self.root / "cargo"
        cargo.write_text(f"""#!/bin/sh
set -eu
test "$1" = build
test "$2" = --locked
test -d ../access-runtime/.git
test -f src/config/target/source.rs
test ! -e smoke/inventory.toml
printf '%s\\n' "$*" >> {shlex.quote(str(self.record))}
while [ "$1" != --target-dir ]; do shift; done
mkdir -p "$2/release"
printf 'remote' > "$2/release/aw-gateway"
""")
        cargo.chmod(0o755)
        environment = patch.dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}")
        environment.start()
        self.addCleanup(environment.stop)

    def test_history_and_inventory(self) -> None:
        with staged_sources(self.aw) as sources:
            self.assertEqual(set(sources.root.iterdir()), {sources.gateway, sources.root / "access-runtime"})
            self.assertEqual(sources.gateway_commit, self.gateway_id)
            for repo in sources.root.iterdir():
                self.assertEqual(git(repo, "rev-list", "--count", "HEAD"), "2")
                self.assertEqual(git(repo, "remote"), "")
                self.assertFalse((repo / "target").exists())
        self.assertFalse(sources.root.exists())

    def test_missing_or_dirty_input_rejected(self) -> None:
        for name in ("lib.rs", "untracked.rs"):
            with self.subTest(name=name):
                path = self.runtime / name
                path.write_text("changed")
                with self.assertRaisesRegex(ValueError, "local changes"), staged_sources(self.aw):
                    self.fail("accepted dirty Runtime")
                if name == "lib.rs":
                    path.write_text("")
                else:
                    path.unlink()
        (self.runtime / ".git").rename(self.root / "detached")
        with self.assertRaisesRegex(ValueError, "Git metadata"), staged_sources(self.aw):
            self.fail("accepted missing Git history")

    def test_same_tree_different_commit_rejected(self) -> None:
        commit(self.runtime, "same tree")
        with self.assertRaisesRegex(AssertionError, "expected.*access-runtime"), staged_sources(self.aw):
            self.fail("accepted incorrect commit")

    def test_remote_tar_includes_both_siblings_and_rechecks_after_transfer(self) -> None:
        host = Mock(runtime="colima")
        host.name = "fixture"

        def transfer(root, command, *, timeout):
            # Exercise the actual tar and shell pipeline on a local path.
            self.assertEqual({p.name for p in root.iterdir()}, {"aw-gateway", "access-runtime"})
            command = command.replace("/tmp/aw-gateway-smoke-fixture", shlex.quote(str(self.remote)))
            command = f"export PATH={shlex.quote(str(self.root))}:$PATH\n" + command
            return LocalRunner().tar_to_command(root, command, timeout=timeout)

        host.tar_to_command.side_effect = transfer
        stage_binaries(Mock(repo_root=self.aw), host, build=True)
        self.assertEqual((self.remote / "aw-gateway").read_text(), "remote")
        first, native, second, remote = self.record.read_text().splitlines()
        self.assertEqual([first, second], ["verified", "verified"])
        self.assertIn("build --locked --release", native)
        self.assertIn("--bins", native)
        self.assertIn("build --locked --release --bin aw-gateway", remote)

        def tamper(root, command, *, timeout):
            (root / "access-runtime/lib.rs").write_text("tampered")
            return transfer(root, command, timeout=timeout)

        self.record.unlink()
        host.tar_to_command.side_effect = tamper
        with self.assertRaisesRegex(AssertionError, "access-runtime"):
            stage_binaries(Mock(repo_root=self.aw), host, build=True)
        self.assertEqual(len(self.record.read_text().splitlines()), 2)

    def test_apple_container_build_mounts_only_inputs_and_output(self) -> None:
        host = Mock(runtime="apple_container", transport="local")
        host.name = "fixture"

        def run(command, *, timeout=60):
            argv = shlex.split(command)
            if argv[0] != "container":
                return
            self.assertEqual(argv[:3], ["container", "run", "--rm"])
            self.assertEqual(argv[-4:-1], ["rust:fixture-bookworm", "sh", "-c"])
            inputs, outputs = [argv[i + 1] for i, arg in enumerate(argv) if arg == "--volume"]
            self.assertTrue(inputs.endswith(":/inputs:ro"))
            self.assertEqual(outputs, f"{self.aw}/target/apple-linux-arm64:/output")
            # Replay the inner shell command against the same two local directories.
            script = argv[-1].replace("/inputs/", shlex.quote(inputs.split(":")[0]) + "/")
            script = script.replace("/output", shlex.quote(outputs.split(":")[0]))
            subprocess.run(["sh", "-c", script], check=True)

        host.check.side_effect = run
        stage_binaries(Mock(repo_root=self.aw), host, build=True)
        first, native, second, helpers = self.record.read_text().splitlines()
        self.assertEqual([first, second], ["verified", "verified"])
        self.assertIn("--bin aw-gateway", native)
        self.assertNotIn("--bin aw-gateway", helpers)
        for binary in BINARIES[1:]:
            self.assertIn("--bin " + binary, helpers)


if __name__ == "__main__":
    unittest.main()
