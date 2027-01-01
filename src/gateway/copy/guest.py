"""AWCP1 guest endpoint, embedded by the Gateway and run with python3 -I -B -S -c."""
import errno
import hashlib
import io
import os
import re
import select
import signal
import stat
import struct
import sys
import zlib
from contextlib import contextmanager

MAGIC = b"AWCP1"
HEADER = struct.Struct("!IQQ")  # path length, file size, mtime in nanoseconds
CHUNK = 64 * 1024
MAX_ENTRIES = 100_000
MAX_BYTES = 16 * 1024**3
MAX_VISITS = 1_000_000
READ_DIR = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW


class Failure(Exception):
    """Only fixed diagnostic codes may cross stderr."""


def require(ok, code="invalid_stream"):
    if not ok:
        raise Failure(code)


INVALID_NAME = re.compile(r"[\\\x00-\x1f\x7f-\x9f]")


def check_name(part):
    require(1 <= len(part) <= 255 and part not in (b".", b"..", b".aw-gateway"), "invalid_path")
    require(not INVALID_NAME.search(part.decode("utf-8")), "invalid_path")


def components(path):
    require(len(path) <= 4096, "invalid_path")
    if not path:
        return []
    parts = path.split(b"/")
    require(len(parts) <= 128, "invalid_path")
    for part in parts:
        check_name(part)
    return parts


def component_matcher(pattern):
    if pattern == b"**":
        return None
    if b"?" not in pattern:
        if b"*" not in pattern:
            return pattern.__eq__
        if pattern.count(b"*") == 1:
            prefix, suffix = pattern.split(b"*")
            if not prefix:
                return lambda name: name.endswith(suffix)
            if not suffix:
                return lambda name: name.startswith(prefix)
            width = len(prefix) + len(suffix)
            return lambda name: len(name) >= width and name.startswith(prefix) and name.endswith(suffix)

    # Star-free segments have a fixed byte width. Check the anchored
    # segments first, then find the earliest non-overlapping occurrence
    # of each middle segment. No backtracking between stars is needed.
    segments = pattern.split(b"*")
    minimum = len(pattern) - len(segments) + 1
    prefix, suffix = segments[0], segments[-1]
    if b"?" not in pattern:
        middle = segments[1:-1]

        def match(name):
            if len(name) < minimum or not name.startswith(prefix) or not name.endswith(suffix):
                return False
            start, end = len(prefix), len(name) - len(suffix)
            for literal in middle:
                pos = name.find(literal, start, end)
                if pos < 0:
                    return False
                start = pos + len(literal)
            return True
    else:
        # Only fixed-width byte wildcards enter the regex engine.
        fixed = [re.compile(b".".join(map(re.escape, s.split(b"?")))) for s in segments]
        if len(fixed) == 1:
            return fixed[0].fullmatch
        first, last, middle = fixed[0], fixed[-1], fixed[1:-1]

        def match(name):
            end = len(name) - len(suffix)
            if len(name) < minimum or not first.match(name) or not last.match(name, end):
                return False
            start = len(prefix)
            for segment in middle:
                found = segment.search(name, start, end)
                if found is None:
                    return False
                start = found.end()
            return True
    return match


def path_matches(parts, pattern, anchored):
    # Start at the leaf. Only the last whole-component globstar can need
    # extending. An unanchored match can leave leading components unused.
    i, j = len(parts) - 1, len(pattern) - 1
    star = -1
    while i >= 0:
        if j < 0 and not anchored:
            return True
        if j >= 0 and pattern[j] is None:
            star, retry = j, i
            j -= 1
        elif j >= 0 and pattern[j](parts[i]):
            i -= 1
            j -= 1
        elif star >= 0:
            retry -= 1
            i, j = retry, star - 1
        else:
            return False
    return j < 0 or (j == 0 and pattern[0] is None)


class Rules:
    def __init__(self):
        self.names = set()
        self.prefixes = ()
        self.endings = ()
        self.globs = []
        self.suffixes = {}
        self.paths = []

    def add(self, parts, anchored):
        # A final globstar must consume at least one descendant.
        if parts[-1] == b"**":
            parts.append(b"*")
        leaf = parts[-1]
        literal = b"?" not in leaf and b"*" not in leaf
        if len(parts) == 1 and not anchored:
            if literal:
                self.names.add(leaf)
            elif b"?" not in leaf and leaf.count(b"*") == 1 and leaf.startswith(b"*"):
                self.endings += (leaf[1:],)
            elif b"?" not in leaf and leaf.count(b"*") == 1 and leaf.endswith(b"*"):
                self.prefixes += (leaf[:-1],)
            else:
                self.globs.append(component_matcher(leaf))
            return
        bucket = self.suffixes.setdefault(leaf, []) if literal else self.paths
        bucket.append(([component_matcher(part) for part in parts], anchored))

    def matches(self, parts):
        leaf = parts[-1]
        if (leaf in self.names or (self.endings and leaf.endswith(self.endings))
                or (self.prefixes and leaf.startswith(self.prefixes))):
            return True
        for match in self.globs:
            if match(leaf):
                return True
        for rules in (self.suffixes.get(leaf, ()), self.paths):
            for pattern, anchored in rules:
                if path_matches(parts, pattern, anchored):
                    return True
        return False


class Filters:
    def __init__(self, program):
        self.any = Rules()
        self.dirs = None
        require(len(program) <= 4092 and program.count(b"\n") < 256, "limit_exceeded")
        if program:
            for rule in program.split(b"\n"):
                self.add(rule)

    def add(self, rule):
        require(len(rule) <= 1024 and rule.count(b"*") <= 16, "limit_exceeded")
        require(not rule.startswith((b"!", b"+ ", b"- ")))
        require(not re.search(r"[\\\[\]\x00-\x1f\x7f-\x9f]", rule.decode("utf-8")))
        anchored = rule.startswith(b"/")
        rule = rule.removeprefix(b"/")
        directory_only = rule.endswith((b"/", b"/***"))
        if rule.endswith(b"/***"):
            rule = rule[:-4]
            require(rule.rsplit(b"/", 1)[-1] != b"**")
        else:
            rule = rule.removesuffix(b"/")
        require(rule.count(b"/") < 128, "limit_exceeded")
        parts = []
        for part in rule.split(b"/"):
            require(part not in (b"", b".", b".."))
            if part == b"**":
                if parts and parts[-1] == part:
                    continue
            else:
                require(b"**" not in part)
            parts.append(part)
        require(parts.count(b"**") <= 4, "limit_exceeded")
        if directory_only and self.dirs is None:
            self.dirs = Rules()
        (self.dirs if directory_only else self.any).add(parts, anchored)

    def excludes(self, parts, entry):
        return self.any.matches(parts) or (
            self.dirs is not None and self.dirs.matches(parts) and entry.is_dir(follow_symlinks=False)
        )


def read_filters():
    # The writer stays open as the download cancellation signal. Read just
    # the declared packet, even when the transport fragments the header.
    def read(size):
        data = bytearray()
        while len(data) < size:
            chunk = os.read(0, size - len(data))
            require(chunk)
            data.extend(chunk)
        return bytes(data)

    size, = struct.unpack(">I", read(4))
    require(size <= 4092, "limit_exceeded")
    try:
        return Filters(read(size))
    except UnicodeError:
        raise Failure("invalid_stream") from None


class Budget:
    def __init__(self):
        self.entries = 0
        self.left = MAX_BYTES - len(MAGIC) - 1 - 32  # end marker and digest

    def entry(self, length, size, mtime):
        require((length == 0) == (self.entries == 0))
        self.entries += 1
        self.left -= 1 + HEADER.size + length + size
        require(self.entries <= MAX_ENTRIES and self.left >= 0, "limit_exceeded")
        require(length <= 4096 and 0 <= mtime < 2**63)


@contextmanager
def directory(base, parts):
    # Resolve each component separately. O_PATH needs only search permission.
    flags = os.O_PATH | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open(b"/", flags) if base is None else os.dup(base)
    try:
        for part in parts:
            child = os.open(part, flags, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


@contextmanager
def opened(parent, name, flags):
    fd = os.open(name, flags, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def snapshot(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def private_mode(fd, mode):
    os.fchmod(fd, mode)
    require(stat.S_IMODE(os.fstat(fd).st_mode) == mode, "permission_denied")


def send(parent, name, must_be_dir, compressed, filters):
    out = sys.stdout.buffer
    gzip = zlib.compressobj(level=1, wbits=31) if compressed else None
    digest = hashlib.sha256()
    budget = Budget()
    visited = 0
    parts = []

    def write(data):
        # The controller holds the pipe open after any initial filter packet.
        require(not select.select([0], [], [], 0)[0], "cancelled")
        digest.update(data)
        out.write(gzip.compress(data) if gzip else data)

    def visit(base, leaf, path):
        nonlocal visited
        before = os.stat(leaf, dir_fd=base, follow_symlinks=False)
        is_dir = stat.S_ISDIR(before.st_mode)
        require(is_dir or stat.S_ISREG(before.st_mode), "unsupported_entry")
        require(path or not must_be_dir or is_dir, "invalid_path")
        flags = READ_DIR if is_dir else os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_NOCTTY
        with opened(base, leaf, flags) as fd:
            info = os.fstat(fd)
            require(snapshot(info) == snapshot(before), "source_changed")
            kind = b"D" if is_dir else b"X" if info.st_mode & stat.S_IXUSR else b"F"
            size = 0 if is_dir else info.st_size
            mtime = 0 if is_dir else max(0, info.st_mtime_ns)
            budget.entry(len(path), size, mtime)
            write(kind + HEADER.pack(len(path), size, mtime) + path)
            if is_dir:
                with os.scandir(fd) as entries:
                    for entry in entries:
                        child = os.fsencode(entry.name)
                        check_name(child)
                        require(len(parts) < 128 and len(path) + bool(path) + len(child) <= 4096,
                                "invalid_path")
                        parts.append(child)
                        if filters is not None:
                            visited += 1
                            require(visited <= MAX_VISITS, "limit_exceeded")
                            if visited % 256 == 0:
                                require(not select.select([0], [], [], 0)[0], "cancelled")
                            if filters.excludes(parts, entry):
                                parts.pop()
                                continue
                        visit(fd, child, path + b"/" + child if path else child)
                        parts.pop()
            else:
                while size:
                    chunk = os.read(fd, min(size, CHUNK))
                    require(chunk, "source_changed")
                    write(chunk)
                    size -= len(chunk)
                require(not os.read(fd, 1), "source_changed")
            after = os.stat(leaf, dir_fd=base, follow_symlinks=False)
            require(snapshot(after) == snapshot(os.fstat(fd)) == snapshot(info), "source_changed")

    write(MAGIC)
    visit(parent, name, b"")
    write(b"E")
    if gzip:
        out.write(gzip.compress(digest.digest()))
        out.write(gzip.flush())
    else:
        out.write(digest.digest())
    out.flush()


class GzipInput(io.RawIOBase):
    """Bound each inflate step, require one complete member and physical EOF."""

    def __init__(self):
        self.decoder = zlib.decompressobj(31)

    def readable(self):
        return True

    def readinto(self, buf):
        if not buf:
            return 0
        decoder = self.decoder
        while not decoder.eof:
            data = decoder.unconsumed_tail or sys.stdin.buffer.read1(CHUNK)
            require(data)
            chunk = decoder.decompress(data, min(len(buf), CHUNK))
            if chunk:
                buf[:len(chunk)] = chunk
                return len(chunk)
        require(not decoder.unused_data and not decoder.unconsumed_tail)
        require(sys.stdin.buffer.read(1) == b"")
        return 0


def clear(parent):
    with os.scandir(parent) as entries:
        for entry in entries:
            if entry.is_dir(follow_symlinks=False):
                with opened(parent, entry.name, READ_DIR) as child:
                    clear(child)
                os.rmdir(entry.name, dir_fd=parent)
            else:
                os.unlink(entry.name, dir_fd=parent)


@contextmanager
def staging(parent):
    name = b".aw-cp-" + os.urandom(16).hex().encode()
    os.mkdir(name, 0o700, dir_fd=parent)
    try:
        with opened(parent, name, READ_DIR) as stage:
            private_mode(stage, 0o700)
            try:
                yield stage
            finally:
                clear(stage)
    finally:
        os.rmdir(name, dir_fd=parent)


def destination(parent, name):
    try:
        info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    except FileNotFoundError:
        return None
    require(stat.S_ISREG(info.st_mode), "destination_exists")
    return snapshot(info)


def unpack(stage, source, replacing):
    digest = hashlib.sha256()
    budget = Budget()

    def read(length):
        data = source.read(length)
        require(len(data) == length)
        digest.update(data)
        return data

    require(read(len(MAGIC)) == MAGIC)
    tree = False
    directories = set()
    while True:
        kind = read(1)
        if kind == b"E":
            break
        require(kind in (b"F", b"X", b"D"))
        if not budget.entries:
            tree = kind == b"D"
            require(not (tree and replacing), "destination_exists")
        else:
            require(tree)
        length, size, mtime = HEADER.unpack(read(HEADER.size))
        budget.entry(length, size, mtime)
        path = read(length)
        parts = [b"root"] + components(path)
        # Require the exact parent spelling even on case-folding mounts.
        if path:
            require(hashlib.sha256(path.rpartition(b"/")[0]).digest() in directories)
        with directory(stage, parts[:-1]) as base:
            leaf = parts[-1]
            if kind == b"D":
                require(size == 0 and mtime == 0)
                os.mkdir(leaf, 0o700, dir_fd=base)
                with opened(base, leaf, READ_DIR) as child:
                    private_mode(child, 0o700)
                directories.add(hashlib.sha256(path).digest())
            else:
                flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
                fd = os.open(leaf, flags, 0o600, dir_fd=base)
                with os.fdopen(fd, "wb") as file:
                    while size:
                        data = read(min(CHUNK, size))
                        file.write(data)
                        size -= len(data)
                    # Empty Python's buffer before setting mtime. Closing the
                    # file must still succeed before the tree can be published.
                    file.flush()
                    private_mode(fd, 0o700 if kind == b"X" else 0o600)
                    os.utime(fd, ns=(os.fstat(fd).st_atime_ns, mtime))
                    require(os.fstat(fd).st_mtime_ns == mtime, "io_error")

    require(budget.entries and source.read(32) == digest.digest())
    require(source.read(1) == b"")
    return tree, digest.digest()


def receive(parent, name, compressed):
    before = destination(parent, name)
    source = io.BufferedReader(GzipInput(), CHUNK) if compressed else sys.stdin.buffer
    with staging(parent) as stage:
        tree, digest = unpack(stage, source, before is not None)
        require(destination(parent, name) == before, "destination_exists")
        if not tree and before is None:
            os.link(b"root", name, src_dir_fd=stage, dst_dir_fd=parent, follow_symlinks=False)
        else:
            os.replace(b"root", name, src_dir_fd=stage, dst_dir_fd=parent)
    sys.stdout.buffer.write(digest)
    sys.stdout.buffer.flush()


def cancel(*_):
    raise Failure("cancelled")


def main():
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, cancel)
    os.umask(0o077)
    op, path, basename, compression = sys.argv[1:]
    path, basename = os.fsencode(path), os.fsencode(basename)
    require(compression in ("gzip", "none"))
    compressed = compression == "gzip"
    require(path.startswith(b"/") and b"//" not in path and len(path) <= 4096, "invalid_path")
    require(len(components(basename)) == 1, "invalid_path")
    trailing = path.endswith(b"/")
    parts = components(path[1:].rstrip(b"/"))
    if op in ("send", "send-filtered"):
        require(parts and basename == parts[-1], "invalid_path")
        filters = read_filters() if op == "send-filtered" else None
        with directory(None, parts[:-1]) as parent:
            send(parent, basename, trailing or filters is not None, compressed, filters)
    else:
        require(op == "receive")
        if trailing:
            parts.append(basename)
        with directory(None, parts[:-1]) as parent:
            receive(parent, parts[-1], compressed)


def fail(code):
    try:
        os.write(2, b"AWCP:" + code.encode("ascii") + b"\n")
    finally:
        # Avoid a second buffered stdout flush after a broken pipe.
        os._exit(1)


try:
    main()
except Failure as error:
    fail(error.args[0])
except UnicodeError:
    fail("invalid_path")
except zlib.error:
    fail("invalid_stream")
except OSError as error:
    fail({
        errno.ENOENT: "path_not_found",
        errno.ELOOP: "invalid_path",
        errno.ENOTDIR: "invalid_path",
        errno.EEXIST: "destination_exists",
        errno.EACCES: "permission_denied",
        errno.EPERM: "permission_denied",
        errno.ENOSPC: "no_space",
        errno.EDQUOT: "no_space",
        errno.EPIPE: "cancelled",
    }.get(error.errno, "io_error"))
except Exception:
    fail("io_error")
