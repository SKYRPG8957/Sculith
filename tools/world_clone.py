#!/usr/bin/env python3
"""Fork a stopped Sculith world into a separate directory using Linux file reflinks."""

import argparse
from collections import Counter
import errno
import json
import os
from pathlib import Path
import shutil
import stat
import sys

from world_snapshot import (
    BLOCK_BYTES, STORAGE_LEASE, _dest, _directory, _fingerprint, _mode, _stage,
    _storage_lease, _sync_directory,
)

if sys.platform == "linux":
    import fcntl

WORLD_JOURNAL = ".sculith-world-checkpoint"
UNAVAILABLE = {errno.ENOSYS, errno.EOPNOTSUPP, errno.ENOTTY, errno.EXDEV, errno.EINVAL}
MAX_TREE_DEPTH = 128


class UnsupportedCloneError(ValueError):
    """The host cannot provide a requested copy-on-write clone."""


def _kernel_clone(source_fd, destination_fd):
    request = getattr(fcntl, "FICLONE", None)
    if request is None:
        raise OSError(errno.ENOSYS, "Python fcntl does not expose Linux FICLONE")
    fcntl.ioctl(destination_fd, request, source_fd)


def _copy_one(source, destination, *, allow_full_copy):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(source, flags), "rb") as reader, destination.open("xb") as writer:
        original = os.fstat(reader.fileno())
        if not stat.S_ISREG(original.st_mode):
            raise ValueError(f"not a regular source file: {source}")
        kind = "reflinked_files"
        try:
            _kernel_clone(reader.fileno(), writer.fileno())
        except OSError as error:
            if error.errno not in UNAVAILABLE:
                raise
            if not allow_full_copy:
                raise UnsupportedCloneError(
                    f"this host cannot reflink {source.name}: {error.strerror}; "
                    "use a reflink-capable filesystem or explicitly pass --allow-full-copy"
                ) from error
            # The fallback must not depend on the state left by an unsuccessful ioctl.
            writer.seek(0)
            writer.truncate()
            reader.seek(0)
            shutil.copyfileobj(reader, writer, length=BLOCK_BYTES)
            kind = "copied_files"
        writer.flush()
        clone = os.fstat(writer.fileno())
        if (original.st_dev, original.st_ino) == (clone.st_dev, clone.st_ino):
            raise ValueError(f"clone is not an independent file: {source}")
        if clone.st_size != original.st_size or _fingerprint(source.lstat()) != _fingerprint(original):
            raise ValueError(f"source file changed during clone: {source}")
        os.utime(writer.fileno(), ns=(original.st_atime_ns, original.st_mtime_ns))
        os.fsync(writer.fileno())
    return kind, original.st_size


def _require_materialized(source):
    if os.path.lexists(source / WORLD_JOURNAL):
        raise ValueError("world checkpoint is awaiting recovery; recover a copy before cloning")


def clone_world(source, output, *, allow_full_copy=False):
    """Clone a materialized offline save; return actual per-method file counters."""
    if sys.platform != "linux":
        raise UnsupportedCloneError("the storage-lease and reflink workflow requires Linux")
    source = _directory(Path(source))
    output = _dest(Path(output), source)
    tally = Counter({"reflinked_files": 0, "copied_files": 0, "logical_bytes": 0})

    def walk(folder, destination, depth):
        if depth >= MAX_TREE_DEPTH:
            raise ValueError("world tree exceeds supported directory depth")
        initial = folder.stat()
        with os.scandir(folder) as entries:
            for entry in entries:
                if depth == 0 and entry.name == STORAGE_LEASE:
                    continue
                path = Path(entry.path)
                mode = _mode(path)
                dest = destination / entry.name
                if stat.S_ISDIR(mode):
                    dest.mkdir()
                    walk(path, dest, depth + 1)
                elif stat.S_ISREG(mode):
                    kind, size = _copy_one(path, dest, allow_full_copy=allow_full_copy)
                    tally[kind] += 1
                    tally["logical_bytes"] += size
                else:
                    raise ValueError(f"unsupported file type: {path}")
        if _fingerprint(folder.lstat()) != _fingerprint(initial):
            raise ValueError(f"source directory changed during clone: {folder}")
        _sync_directory(destination)

    with _storage_lease(source), _stage(output) as stage:
        _require_materialized(source)
        if not stat.S_ISREG(_mode(source / "level.dat")):
            raise ValueError("save directory has no regular level.dat")
        walk(source, stage, 0)
        _require_materialized(source)
    return dict(tally)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-stopped", action="store_true", required=True,
                        help="confirm the source was stopped cleanly and is no longer being modified")
    parser.add_argument("--allow-full-copy", action="store_true",
                        help="permit a byte-copy fallback only where reflinks are unavailable")
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    try:
        tally = clone_world(args.source, args.destination, allow_full_copy=args.allow_full_copy)
    except (OSError, ValueError, RecursionError) as error:
        print(f"offline world clone: {error}", file=sys.stderr)
        return 1
    print(json.dumps(tally, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
