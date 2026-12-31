"""Validate the controller's private profile before importing the SDK."""
from importlib.metadata import version
import os
from pathlib import Path
import ssl
import stat
import sys
import tomllib
from urllib.parse import urlsplit

from .protocol import Failure, matches, require


SDK_VERSION = "1.7.1"
CONFIG_LIMIT = 65536
ALLOWED_ENV = {
    "HOME", "LANG", "PATH", "MODAL_CONFIG_PATH", "MODAL_PROFILE", "MODAL_ENVIRONMENT",
    "MODAL_SANDBOX_V2", "HTTPS_PROXY", "MODAL_DISABLE_API_PROXY", "MODAL_EXTRA_CA_CERT_FILE",
}


def check(condition):
    require(condition, "configuration")


def profile_file(path, profile):
    """Read only a bounded regular file. Pin its directory and descriptor."""
    check(path.is_absolute())
    uid = os.geteuid()
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    directory = os.open(path.parent, flags | os.O_DIRECTORY)
    try:
        parent = os.fstat(directory)
        check(parent.st_uid == uid and not parent.st_mode & 0o077)
        fd = os.open(path.name, flags, dir_fd=directory)
    finally:
        os.close(directory)

    with os.fdopen(fd, "rb") as source:
        info = os.fstat(fd)
        check(stat.S_ISREG(info.st_mode) and info.st_uid == uid and not info.st_mode & 0o077)
        check(info.st_nlink == 1 and 0 < info.st_size <= CONFIG_LIMIT)
        data = source.read(CONFIG_LIMIT + 1)
        check(len(data) == info.st_size)
        profiles = tomllib.loads(data.decode("utf-8"))
        check(profile in profiles)
        for credentials in profiles.values():
            check(isinstance(credentials, dict))
            check(credentials.keys() <= {"token_id", "token_secret", "active"})
            check(isinstance(credentials.get("active", False), bool))
            for name in ("token_id", "token_secret"):
                value = credentials.get(name)
                check(isinstance(value, str) and value.isascii() and value.isprintable())
                check(value and value.strip() == value)
        return info


def routing():
    if "HTTPS_PROXY" in os.environ:
        check("MODAL_DISABLE_API_PROXY" not in os.environ)
        url = os.environ["HTTPS_PROXY"]
        check(matches(r"http://(?:[A-Za-z0-9.-]+|\[[0-9a-fA-F:.]+\])(?::[0-9]+)?/?", url))
        proxy = urlsplit(url)
        check(proxy.hostname and proxy.port != 0)
        # The locked proxy client requires an explicit port.
        if proxy.port is None:
            os.environ["HTTPS_PROXY"] = f"http://{proxy.netloc}:80"
    else:
        check(os.environ["MODAL_DISABLE_API_PROXY"] == "1")

    if "MODAL_EXTRA_CA_CERT_FILE" in os.environ:
        path = Path(os.environ["MODAL_EXTRA_CA_CERT_FILE"])
        check(path.is_absolute())
        info = path.lstat()
        check(stat.S_ISREG(info.st_mode) and info.st_uid in {0, os.geteuid()} and not info.st_mode & 0o022)
        # The SDK warns and ignores an unusable CA file. Fail here instead.
        ssl.create_default_context(cafile=path)


def load_sdk():
    try:
        check(sys.implementation.name == "cpython" and sys.version_info[:2] == (3, 12))
        check(version("modal") == SDK_VERSION)
        check(os.environ.keys() <= ALLOWED_ENV)
        check(os.environ["HOME"] == "/" and os.environ["MODAL_SANDBOX_V2"] == "1")
        check(matches(r"[A-Za-z0-9._-]{1,64}", os.environ["MODAL_PROFILE"]))
        environment = os.environ["MODAL_ENVIRONMENT"]
        check(matches(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", environment))
        check(not environment.lower().startswith("en-"))
        routing()
        path = Path(os.environ["MODAL_CONFIG_PATH"])
        info = profile_file(path, os.environ["MODAL_PROFILE"])
        import modal
        import python_socks.async_.asyncio  # noqa: F401 -- verify the installed proxy extra

        # Modal reads the file at import. Reject a concurrent credential
        # rotation before authorizing any RPC with the loaded configuration.
        current = path.lstat()
        check(os.path.samestat(info, current) and info.st_ctime_ns == current.st_ctime_ns)
        return modal
    except Exception:
        raise Failure("configuration") from None
