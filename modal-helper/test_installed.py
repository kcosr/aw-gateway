"""Verify an installed helper offline with a synthetic profile and real SDK."""
import argparse
from importlib.metadata import distributions
import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import tempfile
from textwrap import dedent
import unittest


HERE = Path(__file__).resolve().parent
PREFIX = None
COMMAND = None
sys.path.insert(0, str(HERE))
from test_helper import CANARY, PROFILE, frame  # noqa: E402


class Installation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if PREFIX is None:
            raise unittest.SkipTest("Run test_installed.py --prefix PATH after installing the helper.")

    def test_lock_and_inventory(self):
        def normalize(name):
            return re.sub(r"[-_.]+", "-", name.lower())

        metadata = {}
        for wheel in distributions(path=[str(PREFIX / "lib" / "wheels")]):
            name = normalize(wheel.name)
            self.assertNotIn(name, metadata)
            metadata[name] = wheel.version
            if name != "types-certifi":
                self.assertTrue(any("license" in str(f).lower() for f in wheel.files), name)
        lock = (HERE / "requirements.lock").read_text()
        expected = {
            name: version for name, version in re.findall(
                r"^([\w-]+)(?:\[api-proxy-support\])?==([\d.]+)", lock, re.M,
            )
        }
        self.assertEqual(metadata, expected)
        for filename in ("requirements.lock", "DEPENDENCIES.md"):
            self.assertEqual((HERE / filename).read_bytes(), (PREFIX / filename).read_bytes())
        inventory = (PREFIX / "DEPENDENCIES.md").read_text()
        for name, version in metadata.items():
            self.assertIn(f"/project/{name}/{version}/", inventory)

    def check(self, profile=PROFILE, env=None, valid=False):
        def read_exact(n):
            data = b""
            while len(data) < n:
                part = parent.recv(n - len(data))
                self.assertTrue(part)
                data += part
            return data

        def receive():
            length, = struct.unpack(">I", read_exact(4))
            self.assertLessEqual(length, 256 * 1024)
            data = read_exact(length)
            self.assertNotIn(CANARY.encode(), data)
            return json.loads(data)

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.toml"
            path.write_text(profile)
            path.chmod(0o600)
            # The current directory must never be used as a module search path.
            (path.parent / "modal.py").write_text("raise RuntimeError('wrong SDK')\n")
            config = dict(
                HOME="/", LANG="C.UTF-8", PATH="/usr/bin:/bin", MODAL_ENVIRONMENT="fixture",
                MODAL_PROFILE="build", MODAL_SANDBOX_V2="1", MODAL_DISABLE_API_PROXY="1",
                MODAL_CONFIG_PATH=str(path),
            )
            config.update(env or {})
            parent, child = socket.socketpair()
            source, writer = os.pipe()
            out, output = os.pipe()
            err, error = os.pipe()
            keep = (child.fileno(), source, output, error)
            for key, fd in zip(("CONTROL", "STDIN", "STDOUT", "STDERR"), keep):
                config[f"AW_MODAL_{key}_FD"] = str(fd)

            with parent, os.fdopen(out, "rb") as stdout, os.fdopen(err, "rb") as stderr:
                parent.settimeout(10)
                with subprocess.Popen(
                    COMMAND, env=config, cwd=directory, pass_fds=keep,
                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                ) as process:
                    child.close()
                    for fd in (source, writer, output, error):
                        os.close(fd)
                    try:
                        parent.sendall(frame("hello"))
                        reply = receive()
                        if valid:
                            self.assertEqual(reply["type"], "hello")
                            self.assertEqual(reply["version"], 1)
                            self.assertEqual(reply["body"], {"helper": "3", "sdk": "1.7.1"})
                            # Invalid operation shape. Never permit a provider RPC.
                            parent.sendall(frame("inspect", unexpected=True))
                            reply = receive()
                            self.assertEqual(reply["body"]["category"], "protocol")
                        else:
                            self.assertEqual(reply["body"]["category"], "configuration")
                        self.assertEqual(reply["type"], "failure")
                        self.assertEqual(process.communicate(timeout=5), (b"", b""))
                        self.assertEqual(process.returncode, 1)
                        self.assertEqual((stdout.read(), stderr.read()), (b"", b""))
                    finally:
                        if process.poll() is None:
                            process.kill()

    def test_isolated_import_and_real_sdk_hello(self):
        self.check(valid=True)

    def run_installed(self, program):
        lib = PREFIX / "lib"
        script = "import sys; sys.path.extend(sys.argv[1:3])\n" + dedent(program)
        subprocess.run(
            [sys.executable, "-IBS", "-c", script, lib, lib / "wheels", HERE],
            env={"HOME": "/", "MODAL_CONFIG_PATH": str(PREFIX / "no-profile"), "MODAL_SANDBOX_V2": "1"},
            cwd="/", check=True, timeout=25,
        )

    def test_installed_resource_converter(self):
        # Exercise the pinned wheel's local serializer without creating a
        # client. This private SDK import is confined to upgrade qualification.
        self.run_installed("""
            from importlib.metadata import version
            from modal._resources import convert_fn_config_to_resources_config as convert
            from aw_modal_helper.provider import sdk_resources
            assert version("modal") == "1.7.1"

            def check(cpu, cpu_limit, memory, memory_limit):
                plan = dict(cpu_milli=cpu, cpu_limit_milli=cpu_limit,
                            memory_mib=memory, memory_limit_mib=memory_limit)
                cores, ram = sdk_resources(plan)
                result = convert(cpu=cores, memory=ram, gpu=None)
                actual = (result.milli_cpu, result.milli_cpu_max, result.memory_mb, result.memory_mb_max)
                expected = (cpu, cpu_limit or 0, memory, memory_limit or 0)
                assert actual == expected, (actual, expected)

            for milli in range(125, 64001):
                check(milli, None, 128, None)
                check(milli, milli, 128, 344064)
            check(125, None, 8192, 8192)
            check(500, 16000, 4096, None)
            check(4000, 16000, 8192, 32768)
            check(1001, 1003, 128, 344064)
        """)

    def test_installed_sdk_errors(self):
        self.run_installed("""
            import modal
            from aw_modal_helper import category
            errors = modal.exception
            mapping = {
                "auth": (errors.AuthError, errors.PermissionDeniedError),
                "not_found": (errors.NotFoundError,),
                "conflict": (errors.AlreadyExistsError, errors.ConflictError),
                "timeout": (errors.TimeoutError, errors.ExecTimeoutError),
                "invalid": (errors.InvalidError,),
                "unavailable": (errors.ConnectionError, errors.ServiceError, errors.ResourceExhaustedError),
            }
            for expected, classes in mapping.items():
                for cls in classes:
                    assert category(cls("x"), modal) == expected, cls
            assert category(RuntimeError("x"), modal) == "unknown"

            # Run the offline provider double with the real SDK exception
            # hierarchy against the installed helper. No client or RPC.
            import unittest
            sys.path.append(sys.argv[3])
            import test_helper
            test_helper.Errors = errors
            suite = unittest.defaultTestLoader.loadTestsFromTestCase(test_helper.Helper)
            result = unittest.TextTestRunner().run(suite)
            sys.exit(not result.wasSuccessful())
        """)

    def test_no_fallback_to_active_profile(self):
        self.check(env={"MODAL_PROFILE": "missing"})

    def test_no_inherited_token_or_proxy_bypass(self):
        for key in ("MODAL_TOKEN_SECRET", "NO_PROXY", "MODAL_SERVER_URL", "PYTHONPATH"):
            with self.subTest(key=key):
                self.check(env={key: CANARY})

    def test_configuration_cannot_redirect_sdk_traffic(self):
        self.check(profile=PROFILE + 'server_url="https://example.invalid"\n')


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, required=True)
    parser.add_argument("--bundled", action="store_true")
    args, remaining = parser.parse_known_args()
    PREFIX = args.prefix.resolve()
    if args.bundled:
        interpreter = PREFIX / "python/install/bin/python3.12"
        if not interpreter.samefile(sys.executable):
            parser.error("run bundled checks with the packaged Python interpreter")
        COMMAND = [interpreter, "-IBS", PREFIX / "bin/main.py"]
    else:
        COMMAND = [PREFIX / "bin/aw-modal-helper"]
    unittest.main(argv=[sys.argv[0], *remaining])
