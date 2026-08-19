#!/usr/bin/env python3
"""Keep a fixed set of programs warm, regardless of what the model predicts.

An observation-source plugin for preload-ng. It reports the binaries listed in a
file, plus everything they link against, so those programs stay in the page
cache even if you have not run them recently enough for the Markov model to
predict them.

    [[system.plugin]]
    name = "pinned"
    command = "/usr/libexec/preload-ng/pinned.py"
    args = ["/etc/preload-ng/pinned.list"]
    user = "nobody"

The list file holds one path per line; blank lines and `#` comments are ignored.

It needs no privileges beyond reading the listed files, which is the point of
running plugins out of process: preload-ng itself holds CAP_SYS_ADMIN, and this
does not need to.

## Protocol

Newline-delimited JSON. The daemon writes one `hello` line to stdin, then reads
messages from stdout until the process exits:

    <- {"type":"hello","protocol":1,"role":"observation_source"}
    -> {"type":"ready","name":"pinned","protocol":1,"origin":"proc_maps"}
    -> {"type":"exe_seen","path":"/usr/bin/vim","pid":0}
    -> {"type":"map_seen","exe":"/usr/bin/vim","path":"/lib/libc.so.6","size":2166408}

`origin` must be stated and must be honest. `file_open` means "this file was
just opened" and counts towards preload-ng's own hit-rate measurement; this
plugin reports a standing set rather than observed opens, so it says
`proc_maps`. Claiming `file_open` here would silently inflate the reported
precision.

Anything written to stderr is forwarded to the daemon's log.
"""

import json
import os
import subprocess
import sys
import time

# How often to re-report the list. The daemon drains whatever has arrived on
# each of its own cycles, so this only needs to be often enough that a newly
# added entry shows up reasonably soon — not to match the daemon's cycle.
INTERVAL_SECONDS = 60

# Re-resolving shared libraries is the expensive part, so cache it and only
# redo it when the binary changes.
_ldd_cache: dict[str, tuple[float, list[tuple[str, int]]]] = {}


def emit(message: dict) -> None:
    """Write one NDJSON message. Flush, or the daemon sees nothing until exit."""
    json.dump(message, sys.stdout)
    sys.stdout.write("\n")
    sys.stdout.flush()


def warn(message: str) -> None:
    emit({"type": "warning", "message": message})


def read_list(path: str) -> list[str]:
    entries = []
    try:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                line = line.split("#", 1)[0].strip()
                if line:
                    entries.append(line)
    except OSError as err:
        warn(f"cannot read {path}: {err}")
    return entries


def shared_objects(binary: str) -> list[tuple[str, int]]:
    """The binary plus every library it links against, with sizes."""
    try:
        stat = os.stat(binary)
    except OSError as err:
        warn(f"cannot stat {binary}: {err}")
        return []

    cached = _ldd_cache.get(binary)
    if cached and cached[0] == stat.st_mtime:
        return cached[1]

    files = [(binary, stat.st_size)]
    try:
        out = subprocess.run(
            ["ldd", binary], capture_output=True, text=True, timeout=10
        )
        for line in out.stdout.splitlines():
            # "libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f...)"
            # "/lib64/ld-linux-x86-64.so.2 (0x00007f...)"
            candidate = line.split("=>")[-1].strip().split(" (0x")[0].strip()
            # Skip vdso and friends: they have no file to warm.
            if not candidate.startswith("/"):
                continue
            try:
                files.append((candidate, os.stat(candidate).st_size))
            except OSError:
                continue
    except (OSError, subprocess.SubprocessError) as err:
        # A statically linked binary is still worth reporting on its own.
        warn(f"ldd failed for {binary}: {err}")

    _ldd_cache[binary] = (stat.st_mtime, files)
    return files


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} LIST_FILE", file=sys.stderr)
        return 2
    list_path = sys.argv[1]

    # The daemon sends hello on stdin. Read it if it is there, but do not
    # require it — being tolerant here makes the plugin easy to test by hand.
    try:
        line = sys.stdin.readline()
        if line.strip():
            hello = json.loads(line)
            if hello.get("protocol") != 1:
                print(
                    f"daemon speaks protocol {hello.get('protocol')}, this plugin speaks 1",
                    file=sys.stderr,
                )
                return 1
    except (OSError, ValueError):
        pass

    # `proc_maps`, not `file_open`: this is a standing set, not observed opens.
    emit({"type": "ready", "name": "pinned", "protocol": 1, "origin": "proc_maps"})

    while True:
        for binary in read_list(list_path):
            files = shared_objects(binary)
            if not files:
                continue
            # pid 0 marks "not a live process". The daemon only uses the pid to
            # tell processes apart within one cycle.
            emit({"type": "exe_seen", "path": binary, "pid": 0})
            for path, size in files:
                emit(
                    {
                        "type": "map_seen",
                        "exe": binary,
                        "path": path,
                        "size": size,
                    }
                )
        time.sleep(INTERVAL_SECONDS)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(0)
    except BrokenPipeError:
        # The daemon went away.
        sys.exit(0)
