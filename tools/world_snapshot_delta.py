#!/usr/bin/env python3
"""Create, verify or restore one incremental layer on a full offline Sculith snapshot."""

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import stat
import sys

from world_snapshot import (
    MANIFEST, MAX_MANIFEST_BYTES, STORAGE_LEASE, _dest, _directory, _fingerprint, _inventory,
    _mode, _read_file, _require_unchanged_sources, _stage, _storage_lease, _sync_directory, _validate,
)

KIND = "sculith-offline-delta"
WORLD_JOURNAL = ".sculith-world-checkpoint"
RESERVED = {WORLD_JOURNAL, STORAGE_LEASE}


def _read_manifest(root, *, fingerprints=None):
    path = root / MANIFEST
    if not stat.S_ISREG(_mode(path)):
        raise ValueError("snapshot manifest is not a regular file")
    if fingerprints is not None:
        fingerprints[root] = _fingerprint(root.lstat())
    with path.open("rb") as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ValueError("snapshot manifest is not a regular file")
        raw = stream.read(MAX_MANIFEST_BYTES + 1)
    if len(raw) > MAX_MANIFEST_BYTES:
        raise ValueError("snapshot manifest is too large")
    observed = _fingerprint(before)
    if len(raw) != before.st_size or observed != _fingerprint(path.lstat()):
        raise ValueError(f"snapshot manifest changed while reading: {path}")
    if fingerprints is not None:
        fingerprints[path] = observed
    value = json.loads(raw)
    if not isinstance(value, dict) or type(value.get("version")) is not int or value["version"] != 1:
        raise ValueError("unsupported snapshot manifest version")
    return value, hashlib.sha256(raw).hexdigest()


def _path(value):
    if not isinstance(value, str) or not value or chr(0) in value or "\\" in value or ":" in value:
        raise ValueError("invalid snapshot path")
    path = PurePosixPath(value)
    if path.is_absolute() or path.as_posix() != value or ".." in path.parts or not path.parts:
        raise ValueError("invalid snapshot path")
    return path


def _parents(files):
    return {ancestor.as_posix() for path in files
            for ancestor in _path(path).parents if ancestor != PurePosixPath(".")}


def _inventory_schema(inventory):
    if not isinstance(inventory, dict) or inventory.get("version") != 1:
        raise ValueError("invalid snapshot inventory")
    directories, files = inventory.get("directories"), inventory.get("files")
    if not isinstance(directories, list) or not isinstance(files, dict):
        raise ValueError("invalid snapshot inventory")
    for path in directories:
        _path(path)
    for path, info in files.items():
        _path(path)
        if not isinstance(info, dict) or set(info) != {"bytes", "sha256"}:
            raise ValueError("invalid file fingerprint")
        size, digest = info["bytes"], info["sha256"]
        if (type(size) is not int or not 0 <= size <= 2**63 - 1
                or not isinstance(digest, str) or len(digest) != 64
                or any(c not in "0123456789abcdef" for c in digest)):
            raise ValueError("invalid file fingerprint")
    directory_set = set(directories)
    if (len(directory_set) != len(directories) or directory_set.intersection(files)
            or not (_parents(directories) | _parents(files)) <= directory_set):
        raise ValueError("inconsistent snapshot paths")
    if "level.dat" not in files or RESERVED.intersection(directory_set | files.keys()):
        raise ValueError("snapshot has no materialized level.dat or contains a reserved path")


def _full(base, expected_digest=None, *, fingerprints=None):
    manifest, digest = _read_manifest(base, fingerprints=fingerprints)
    if expected_digest is not None and digest != expected_digest:
        raise ValueError("base manifest does not match this incremental version")
    if "kind" in manifest:
        raise ValueError("incremental snapshots require a single full base")
    actual = _inventory(_directory(base / "data"), fingerprints=fingerprints)
    _inventory_schema(manifest)
    _validate(actual, manifest)
    return manifest, digest


def _changed(before, after):
    files = before["files"]
    return {path: info for path, info in after["files"].items() if files.get(path) != info}


def _assert_materialized(world):
    if os.path.lexists(world / WORLD_JOURNAL):
        raise ValueError("world checkpoint is awaiting recovery; recover a copy before making a delta")


def _write_manifest(stage, value):
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":")).encode("utf-8")
    if len(encoded) > MAX_MANIFEST_BYTES:
        raise ValueError("incremental manifest is too large")
    with (stage / MANIFEST).open("xb") as stream:
        stream.write(encoded)
        stream.flush()
        os.fsync(stream.fileno())


def create_delta(world, base, delta):
    """Create one sparse version from a stopped materialized save and a full snapshot."""
    world, base = _directory(Path(world)), _directory(Path(base))
    delta = _dest(Path(delta), world)
    _dest(delta, base)
    _dest(world, base)
    base_fingerprints = {}
    baseline, digest = _full(base, fingerprints=base_fingerprints)
    with _storage_lease(world) as leased, _stage(delta) as stage:
        _assert_materialized(world)
        fingerprints = {}
        current = _inventory(world, omit_storage_lease=leased, fingerprints=fingerprints)
        _inventory_schema(current)
        mtime_ns = {path: fingerprints[world / path][3] for path in current["files"]}
        changed = _changed(baseline, current)
        payload = stage / "data"
        payload.mkdir()
        for relative in sorted(_parents(changed), key=lambda path: len(_path(path).parts)):
            (payload / relative).mkdir()
        for name, fingerprint in changed.items():
            actual = _read_file(world / name, payload / name)
            if actual != fingerprint:
                raise ValueError(f"world changed during capture: {name}")
        _assert_materialized(world)
        for relative in _parents(changed):
            _sync_directory(payload / relative)
        _sync_directory(payload)
        _write_manifest(stage, {"version": 1, "kind": KIND, "base_sha256": digest,
                                "inventory": current, "mtime_ns": mtime_ns})
        _require_unchanged_sources(fingerprints)
        _require_unchanged_sources(base_fingerprints)


def _verified(base, delta):
    record, _ = _read_manifest(delta)
    if record.get("kind") != KIND or not isinstance(record.get("base_sha256"), str):
        raise ValueError("not a supported incremental snapshot")
    before, _ = _full(base, record["base_sha256"])
    after, mtimes = record.get("inventory"), record.get("mtime_ns")
    _inventory_schema(after)
    if (not isinstance(mtimes, dict) or after["files"].keys() != mtimes.keys()
            or any(type(ns) is not int or not -(2**63) <= ns <= 2**63 - 1 for ns in mtimes.values())):
        raise ValueError("invalid modification timestamps")
    changed = _changed(before, after)
    payload = _inventory(_directory(delta / "data"), require_level=False)
    if payload["files"] != changed or set(payload["directories"]) != _parents(changed):
        raise ValueError("incremental payload does not match manifest")
    return after, mtimes, changed


def verify_delta(base, delta):
    """Verify both versions, including the identity of the full base."""
    _verified(_directory(Path(base)), _directory(Path(delta)))


def restore_delta(base, delta, world):
    """Materialize a new complete world, never modifying the base or delta."""
    base, delta = _directory(Path(base)), _directory(Path(delta))
    output = _dest(Path(world), delta)
    _dest(output, base)
    after, mtimes, changed = _verified(base, delta)
    with _stage(output) as stage:
        directories = sorted(after["directories"], key=lambda path: len(_path(path).parts))
        for path in directories:
            (stage / path).mkdir()
        for name, fingerprint in after["files"].items():
            src = (delta if name in changed else base) / "data" / name
            dest = stage / name
            if _read_file(src, dest) != fingerprint:
                raise ValueError(f"checksum changed during restoration: {name}")
            with dest.open("r+b") as stream:
                os.utime(dest, ns=(mtimes[name], mtimes[name]))
                os.fsync(stream.fileno())
        for path in reversed(directories):
            _sync_directory(stage / path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="subcommand", required=True)
    create = commands.add_parser("create")
    create.add_argument("--server-stopped", action="store_true", required=True)
    create.add_argument("world", type=Path)
    create.add_argument("base", type=Path)
    create.add_argument("delta", type=Path)
    for name in ("verify", "restore"):
        action = commands.add_parser(name)
        action.add_argument("base", type=Path)
        action.add_argument("delta", type=Path)
        if name == "restore":
            action.add_argument("world", type=Path)
    args = parser.parse_args()
    try:
        if args.subcommand == "create":
            create_delta(args.world, args.base, args.delta)
        elif args.subcommand == "verify":
            verify_delta(args.base, args.delta)
        else:
            restore_delta(args.base, args.delta, args.world)
    except (OSError, ValueError, RecursionError) as error:
        print(f"incremental world snapshot: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
