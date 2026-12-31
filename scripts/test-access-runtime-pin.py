#!/usr/bin/env python3
"""Exercise Gateway's Runtime contract without a sibling checkout or credentials."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]
VALIDATOR = ROOT / "scripts" / "release-tools" / "verify.py"
MANIFEST = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
LOCK = (ROOT / "Cargo.lock").read_text(encoding="utf-8")
PINS = (ROOT / "DEPENDENCIES.toml").read_text(encoding="utf-8")
PRODUCTION = (
    "access-async-contracts",
    "access-execution-context",
    "access-flow-relay",
    "access-flow-tls",
    "access-flow-unix",
    "access-identity",
    "access-tls-trust",
)
LINUX = ("access-flow", "access-flow-conformance")
RUNTIME = (*PRODUCTION, *LINUX, "access-tls-trust-windows")
LINUX_DEV = """target.'cfg(target_os = "linux")'.dev-dependencies"""
VERSION = tomllib.loads(MANIFEST)["dependencies"]["access-flow-relay"]["version"]


def line_for(name: str, section: str = "dependencies") -> str:
    table = MANIFEST.split(f"[{section}]\n", 1)[1].split("\n[", 1)[0]
    (line,) = (line for line in table.splitlines() if line.startswith(f"{name} = "))
    return line


def change(source: str, before: str, after: str) -> str:
    if source.count(before) != 1 or before == after:
        raise AssertionError(f"expected one distinct mutation of {before!r}")
    return source.replace(before, after)


def validate(
    *, manifest: str = MANIFEST, lock: str = LOCK, pins: str | None = PINS
) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as directory:
        product = Path(directory) / "aw-gateway"
        product.mkdir()
        (product / "Cargo.toml").write_text(manifest, encoding="utf-8")
        (product / "Cargo.lock").write_text(lock, encoding="utf-8")
        if pins is not None:
            (product / "DEPENDENCIES.toml").write_text(pins, encoding="utf-8")
        return subprocess.run(
            [sys.executable, "-I", "-B", str(VALIDATOR), "--product", "aw-gateway",
             "--root", str(product), "--schema-only"],
            capture_output=True, text=True, check=False,
        )


class GatewayContract(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        result = validate()
        if result.returncode:
            raise AssertionError(f"unmodified input failed: {result.stderr}")
        if json.loads(result.stdout) != tomllib.loads(PINS)["dependencies"]:
            raise AssertionError("validator did not report the selected Runtime identity")

    def reject(self, **mutation) -> None:
        result = validate(**mutation)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("verification failed:", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_required_edges(self) -> None:
        for name in (*PRODUCTION, *LINUX):
            with self.subTest(name=name):
                line = line_for(name, LINUX_DEV if name in LINUX else "dependencies")
                self.reject(manifest=change(MANIFEST, line, ""))
        dev = line_for("access-flow-relay", "dev-dependencies")
        self.reject(manifest=change(MANIFEST, dev, ""))
        self.reject(manifest=change(MANIFEST, dev, "") + f"\n[target.'cfg(unix)'.dev-dependencies]\n{dev}\n")
        self.reject(manifest=change(MANIFEST, LINUX_DEV, "target.'cfg(unix)'.dev-dependencies"))

    def test_relay_fixture_is_test_only(self) -> None:
        dev = line_for("access-flow-relay", "dev-dependencies")
        for replacement in ["", '[]', '["other"]', '["test-support", "other"]',
                            '["test-support", "test-support"]', '"test-support"']:
            with self.subTest(replacement=replacement):
                mutated = change(dev, ', features = ["test-support"]',
                                 f", features = {replacement}" if replacement else "")
                self.reject(manifest=change(MANIFEST, dev, mutated))
        prod = line_for("access-flow-relay")
        self.reject(manifest=change(MANIFEST, prod, dev))

    def test_sources_and_selectors(self) -> None:
        for section, name in [("dependencies", "access-flow-tls"),
                              ("dev-dependencies", "access-flow-relay"),
                              (LINUX_DEV, "access-flow")]:
            line = line_for(name, section)
            for selector in ['git = "https://example.invalid/runtime.git"', 'branch = "main"',
                             'tag = "v0.1.0"', 'rev = "' + "0" * 40 + '"',
                             'package = "access-flow"', 'default-features = false',
                             'optional = true']:
                with self.subTest(section=section, selector=selector):
                    mutated = line.removesuffix(" }") + f", {selector} }}"
                    self.reject(manifest=change(MANIFEST, line, mutated))
            for before, after in [("../access-runtime/", "../other/"),
                                  ("../access-runtime/", ".././access-runtime/"),
                                  (VERSION, "=99.99.99"), (VERSION, VERSION[1:])]:
                with self.subTest(section=section, after=after):
                    self.reject(manifest=change(MANIFEST, line, change(line, before, after)))

    def test_redirects_and_extra_edges(self) -> None:
        for table in ["patch.crates-io", "replace"]:
            with self.subTest(table=table):
                self.reject(manifest=MANIFEST + f"\n[{table}]\n" + line_for("access-flow-tls") + "\n")
        edge = line_for("access-flow-tls")
        for extra in [edge.replace("access-flow-tls", "access-unreviewed"),
                      edge.replace("access-flow-tls =", 'alias =').replace(
                          "{ path", '{ package = "access-flow-tls", path')]:
            self.reject(manifest=MANIFEST + f"\n[build-dependencies]\n{extra}\n")

    def test_lock(self) -> None:
        for name in RUNTIME:
            with self.subTest(name=name):
                header = f'[[package]]\nname = "{name}"\n'
                self.reject(lock=change(LOCK, header, header.replace(name, "absent")))
                self.reject(lock=change(LOCK, header, header + 'source = "registry+https://example.invalid"\n'))
                self.reject(lock=change(LOCK, header + f'version = "{VERSION[1:]}"',
                                        header + 'version = "99.99.99"'))
                self.reject(lock=LOCK + f'\n{header}version = "99.99.99"\n')
        self.reject(lock=LOCK + '\n[[package]]\nname = "access-unreviewed"\nversion = "99.99.99"\n')

    def test_pin_schema(self) -> None:
        self.reject(pins=None)
        self.reject(pins=PINS.replace("schema_version = 1", "schema_version = true"))
        self.reject(pins=PINS + 'branch = "main"\n')
        self.reject(pins=PINS + PINS)
        self.reject(pins=PINS.replace("access-runtime", "agent-protocols"))
        for value in tomllib.loads(PINS)["dependencies"]["access-runtime"].values():
            self.reject(pins=change(PINS, value, value[:12]))
            self.reject(pins=change(PINS, value, "A" * 40))


if __name__ == "__main__":
    unittest.main()
