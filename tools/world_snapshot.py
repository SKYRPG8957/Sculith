#!/usr/bin/env python3
"""Create, verify, or restore a checksummed Sculith save directory offline."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import stat
import sys
import tempfile

if sys.platform == "linux":
    import fcntl

MANIFEST = "manifest.json"
STORAGE_LEASE = ".sculith-storage.lock"
MAX_MANIFEST_BYTES = 16 * 1024 * 1024
BLOCK_BYTES = 1024 * 1024


def _mode(path):
    info = path.lstat()
    if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
        raise ValueError(f"symbolic link or reparse point is not supported: {path}")
    return info.st_mode


def _directory(path):
    if not stat.S_ISDIR(_mode(path)):
        raise ValueError(f"not a directory: {path}")
    return path.resolve(strict=True)


def _dest(path, source):
    target = _directory(path.parent) / path.name
    if target == source or source in target.parents or target in source.parents:
        raise ValueError("source and destination must be separate directory trees")
    return target


def _sync_directory(path):
    # Windows has no portable Python directory fsync.
    if os.name == "posix":
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


@contextmanager
def _stage(target):
    if os.path.lexists(target):
        raise FileExistsError(target)
    lock = target.with_name(f".{target.name}.sculith-snapshot.lock")
    with lock.open("xb"):
        pass
    try:
        with tempfile.TemporaryDirectory(prefix=".sculith-snapshot-", dir=target.parent) as tmp:
            output = Path(tmp) / "output"
            output.mkdir(mode=0o700)
            yield output
            _sync_directory(output)
            if os.path.lexists(target):
                raise FileExistsError(target)
            # All staging writes are beneath target.parent. Other invocations
            # of this tool honor the sibling lock; the parent must be trusted.
            output.rename(target)
            _sync_directory(target.parent)
    finally:
        lock.unlink()


@contextmanager
def _storage_lease(world):
    if sys.platform != "linux":
        yield False
        return
    path = world / STORAGE_LEASE
    flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK
    try:
        fd = os.open(path, flags, 0o600)
    except OSError as error:
        raise ValueError(f"cannot open storage lease: {error}") from error
    try:
        opened = os.fstat(fd)
        if not stat.S_ISREG(opened.st_mode):
            raise ValueError("storage lease is not a regular file")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise ValueError(f"Sculith storage is in use: {world}") from error
        named = path.lstat()
        if not stat.S_ISREG(named.st_mode) or (opened.st_dev, opened.st_ino) != (named.st_dev, named.st_ino):
            raise ValueError("storage lease changed while opening")
        yield True
    finally:
        # Closing releases the OS lease; unlinking would let another process lock a second inode.
        os.close(fd)


def _fingerprint(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _read_file(source, output=None):
    digest = hashlib.sha256()
    count = 0
    with source.open("rb") as reader:
        before = os.fstat(reader.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ValueError(f"not a regular file: {source}")
        if output is not None:
            with output.open("xb") as writer:
                for block in iter(lambda: reader.read(BLOCK_BYTES), b""):
                    digest.update(block)
                    count += len(block)
                    writer.write(block)
                writer.flush()
                os.utime(output, ns=(before.st_atime_ns, before.st_mtime_ns))
                os.fsync(writer.fileno())
        else:
            for block in iter(lambda: reader.read(BLOCK_BYTES), b""):
                digest.update(block)
                count += len(block)
        after = source.lstat()
        if count != before.st_size or _fingerprint(before) != _fingerprint(after):
            raise ValueError(f"source changed while reading: {source}")
    return {"bytes": count, "sha256": digest.hexdigest()}


def _inventory(source, output=None, *, omit_storage_lease=False, require_level=True,
               fingerprints=None):
    directories = []
    files = {}
    bytes_listed = 0

    def walk(folder, dest):
        nonlocal bytes_listed
        before = folder.lstat()
        if fingerprints is not None:
            fingerprints[folder] = _fingerprint(before)
        for entry in sorted(folder.iterdir()):
            if omit_storage_lease and folder == source and entry.name == STORAGE_LEASE:
                continue
            mode = _mode(entry)
            rel = entry.relative_to(source).as_posix()
            child = None if dest is None else dest / entry.name
            # Bound the manifest work before materializing another entry.
            bytes_listed += len(rel.encode("utf-8", "surrogatepass")) + 100
            if bytes_listed > MAX_MANIFEST_BYTES:
                raise ValueError("snapshot manifest capacity exceeded")
            if stat.S_ISDIR(mode):
                directories.append(rel)
                if child is not None:
                    child.mkdir()
                walk(entry, child)
            elif stat.S_ISREG(mode):
                if fingerprints is not None:
                    observed = _fingerprint(entry.lstat())
                files[rel] = _read_file(entry, child)
                if fingerprints is not None:
                    if observed != _fingerprint(entry.lstat()):
                        raise ValueError(f"source changed during capture: {entry}")
                    fingerprints[entry] = observed
            else:
                raise ValueError(f"unsupported file type: {entry}")
        if _fingerprint(before) != _fingerprint(folder.lstat()):
            raise ValueError(f"source directory changed: {folder}")
        if dest is not None:
            _sync_directory(dest)

    walk(source, output)
    if require_level and "level.dat" not in files:
        raise ValueError("save directory has no regular level.dat")
    return {"version": 1, "directories": directories, "files": files}


def _require_unchanged_sources(fingerprints):
    # Check the entries already visited, including directories (which catch
    # additions/removals). Don't re-read entire region files a second time.
    for path, observed in fingerprints.items():
        try:
            current = _fingerprint(path.lstat())
        except (FileNotFoundError, NotADirectoryError) as error:
            raise ValueError(f"source changed during capture: {path}") from error
        if observed != current:
            raise ValueError(f"source changed during capture: {path}")


def _manifest(snapshot):
    path = snapshot / MANIFEST
    if not stat.S_ISREG(_mode(path)):
        raise ValueError("snapshot manifest is not a regular file")
    with path.open("rb") as file:
        data = file.read(MAX_MANIFEST_BYTES + 1)
    if len(data) > MAX_MANIFEST_BYTES:
        raise ValueError("snapshot manifest is too large")
    value = json.loads(data)
    if not isinstance(value, dict) or type(value.get("version")) is not int or value["version"] != 1:
        raise ValueError("unsupported snapshot manifest version")
    if not isinstance(value.get("directories"), list) or not isinstance(value.get("files"), dict):
        raise ValueError("invalid snapshot manifest")
    return value


def _validate(actual, expected):
    # Manifest keys are never used as input paths for reading or writing.
    if actual["directories"] != expected["directories"] or actual["files"].keys() != expected["files"].keys():
        raise ValueError("snapshot data does not match manifest paths")
    for path, fingerprint in actual["files"].items():
        if fingerprint != expected["files"][path]:
            raise ValueError(f"snapshot checksum or size mismatch: {path}")


def create_snapshot(world, snapshot):
    """Snapshot a cleanly stopped server's save into a new directory."""
    world = _directory(Path(world))
    with _storage_lease(world) as leased, _stage(_dest(Path(snapshot), world)) as stage:
        data = stage / "data"
        data.mkdir()
        fingerprints = {}
        manifest = json.dumps(
            _inventory(world, data, omit_storage_lease=leased, fingerprints=fingerprints),
            sort_keys=True,
            separators=(",", ":"),
        )
        encoded = manifest.encode("utf-8")
        if len(encoded) > MAX_MANIFEST_BYTES:
            raise ValueError("snapshot manifest is too large")
        with (stage / MANIFEST).open("xb") as file:
            file.write(encoded)
            file.flush()
            os.fsync(file.fileno())
        _require_unchanged_sources(fingerprints)


def verify_snapshot(snapshot):
    """Read all snapshot data and compare its checksums and tree inventory."""
    snapshot = _directory(Path(snapshot))
    expected = _manifest(snapshot)
    _validate(_inventory(_directory(snapshot / "data")), expected)


def restore_snapshot(snapshot, world):
    """Restore verified raw bytes and relative paths into a new save directory."""
    snapshot = _directory(Path(snapshot))
    expected = _manifest(snapshot)
    with _stage(_dest(Path(world), snapshot)) as stage:
        _validate(_inventory(_directory(snapshot / "data"), stage), expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    create = commands.add_parser("create", help="copy a cleanly stopped server's save")
    create.add_argument("--server-stopped", action="store_true", required=True,
                        help="confirm that no server or other process is writing to the save")
    create.add_argument("world", type=Path)
    create.add_argument("snapshot", type=Path)
    verify = commands.add_parser("verify", help="check snapshot files and the manifest")
    verify.add_argument("snapshot", type=Path)
    restore = commands.add_parser("restore", help="restore into a new, non-existing directory")
    restore.add_argument("snapshot", type=Path)
    restore.add_argument("world", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "create":
            create_snapshot(args.world, args.snapshot)
        elif args.command == "verify":
            verify_snapshot(args.snapshot)
        else:
            restore_snapshot(args.snapshot, args.world)
    except (OSError, ValueError, RecursionError) as error:
        print(f"world snapshot: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
