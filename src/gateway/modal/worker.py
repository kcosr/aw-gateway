"""Guest-side worker guard for Modal exclusive owners.

Gateway supplies a static profile as JSON and a framed pipe on stdin.
Announce the worker PID before allowing it to use the raw output streams.
"""
from contextlib import suppress
import json
import os
import signal
import struct
import sys

HDR = struct.Struct("!BI")
MAX_DATA, IO_TIMEOUT, EXIT_TIMEOUT = 65536, 20, 15


class Fail(Exception):
    pass


def _fail(_sig, _frame):
    raise Fail()


def _read_exact(n):
    buf = bytearray()
    while len(buf) < n:
        chunk = os.read(0, n - len(buf))
        if not chunk:
            raise Fail()
        buf.extend(chunk)
    return bytes(buf)


def _write_all(fd, data):
    view = memoryview(data)
    while view:
        n = os.write(fd, view)
        if n <= 0:
            raise Fail()
        view = view[n:]


def _run():
    if len(sys.argv) != 2:
        raise Fail()
    cfg = json.loads(sys.argv[1])
    argv, env = cfg["argv"], cfg["env"]
    in_r, in_w = os.pipe()
    gate_r, gate_w = os.pipe()
    pid, reaped = None, False
    try:
        pid = os.fork()
        if pid == 0:
            try:
                os.setsid()
                os.dup2(in_r, 0)
                for fd in (in_r, in_w, gate_w):
                    os.close(fd)
                ok = os.read(gate_r, 1) == b"G"
                os.close(gate_r)
                if ok:
                    # Python ignores these signals. Restore native pipe and file
                    # limit behavior for the selected executable.
                    for sig in (signal.SIGPIPE, signal.SIGXFSZ):
                        signal.signal(sig, signal.SIG_DFL)
                    os.execve(argv[0], argv, env)
            except BaseException:
                pass
            os._exit(127)
        os.close(in_r)
        os.close(gate_r)
        in_r = gate_r = None
        signal.signal(signal.SIGPIPE, signal.SIG_IGN)
        for sig in (signal.SIGALRM, signal.SIGCHLD, signal.SIGTERM, signal.SIGINT):
            signal.signal(sig, _fail)
        _write_all(1, f"{pid}\n".encode("ascii"))
        _write_all(gate_w, b"G")
        os.close(gate_w)
        gate_w = None

        while True:
            signal.alarm(IO_TIMEOUT)
            tag, length = HDR.unpack(_read_exact(5))
            if tag == 0 and length == 0:
                continue
            if tag == 1 and 1 <= length <= MAX_DATA:
                data = _read_exact(length)
                signal.alarm(IO_TIMEOUT)
                _write_all(in_w, data)
            elif tag == 3 and length == 0:
                break
            else:
                raise Fail()

        signal.signal(signal.SIGCHLD, signal.SIG_DFL)
        os.close(in_w)
        in_w = None
        # Final delivery and worker shutdown share one bounded grace period.
        signal.alarm(EXIT_TIMEOUT)
        if os.read(0, 1) != b"":
            raise Fail()
        _, st = os.waitpid(pid, 0)
        reaped = True
        signal.alarm(0)
        if not (os.WIFEXITED(st) and os.WEXITSTATUS(st) == 0):
            raise Fail()
        return 0
    except BaseException:
        signal.alarm(0)
        for sig in (signal.SIGALRM, signal.SIGCHLD):
            signal.signal(sig, signal.SIG_DFL)
        if gate_w is not None:
            with suppress(OSError):
                os.close(gate_w)
            gate_w = None
        if pid is not None and pid > 0:
            with suppress(ProcessLookupError, PermissionError):
                os.killpg(pid, signal.SIGKILL)
            if not reaped:
                with suppress(ProcessLookupError, PermissionError):
                    os.kill(pid, signal.SIGKILL)
                with suppress(ChildProcessError):
                    os.waitpid(pid, 0)
        return 1
    finally:
        signal.alarm(0)
        for fd in (in_r, in_w, gate_r, gate_w):
            if fd is not None:
                with suppress(OSError):
                    os.close(fd)


os._exit(_run())
