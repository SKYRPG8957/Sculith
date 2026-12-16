"""Verify trusted, digest-pinned local Sculith plugin packages and prepare inert copies."""
import argparse
from contextlib import contextmanager, nullcontext
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile


MAX_LOCK = 96 * 1024
MAX_PACKAGE = 256 * 1024 * 1024
MAX_TOTAL = 512 * 1024 * 1024
MAX_PACKAGES = 64
PACKAGE_FILE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,94}\.(?:wasm|so|dylib|dll)")
PACKAGE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,47}")
SHA256 = re.compile(r"[0-9a-f]{64}")


@contextmanager
def regular_file(path):
    declared = path.lstat()
    if not stat.S_ISREG(declared.st_mode):
        raise ValueError(f"not a regular file: {path.name}")
    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0)
    flags |= getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_NOFOLLOW", 0)
    with os.fdopen(os.open(path, flags), "rb") as stream:
        opened = os.fstat(stream.fileno())
        if not stat.S_ISREG(opened.st_mode) or not os.path.samestat(declared, opened):
            raise ValueError(f"file changed before opening: {path.name}")
        yield stream, opened
        after = os.fstat(stream.fileno())
        named = path.lstat()
        if (not stat.S_ISREG(named.st_mode) or not os.path.samestat(opened, named)
                or (opened.st_size, opened.st_mtime_ns, opened.st_ctime_ns)
                != (after.st_size, after.st_mtime_ns, after.st_ctime_ns)):
            raise ValueError(f"file changed while reading: {path.name}")


def distinct_pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON property: {key}")
        result[key] = value
    return result


def load_lock(path, native_abi):
    with regular_file(path) as (stream, _):
        raw = stream.read(MAX_LOCK + 1)
    if len(raw) > MAX_LOCK:
        raise ValueError("lock file too large")
    lock = json.loads(raw, object_pairs_hook=distinct_pairs)
    if (not isinstance(lock, dict) or set(lock) != {"format", "plugins"}
            or type(lock["format"]) is not int or lock["format"] != 1
            or not isinstance(lock["plugins"], list)
            or not 1 <= len(lock["plugins"]) <= MAX_PACKAGES):
        raise ValueError("expected format 1 and 1–64 plugins")
    ids, paths, total = set(), set(), 0
    for package in lock["plugins"]:
        if not isinstance(package, dict):
            raise ValueError("expected a package record")
        kind = package.get("kind")
        wanted = {"id", "file", "kind", "sha256", "size"}
        if kind == "native":
            wanted.add("abi")
        if kind not in ("wasm", "native") or set(package) != wanted:
            raise ValueError("invalid package kind or fields")
        name, file, digest, size = (package[key] for key in ("id", "file", "sha256", "size"))
        if not isinstance(name, str) or not PACKAGE_ID.fullmatch(name):
            raise ValueError("invalid plugin ID")
        if not isinstance(file, str) or not PACKAGE_FILE.fullmatch(file):
            raise ValueError("invalid plugin filename")
        if (kind == "wasm") != file.endswith(".wasm"):
            raise ValueError("plugin extension does not match package kind")
        if name.casefold() in ids or file.casefold() in paths:
            raise ValueError("duplicate plugin ID or filename (case-insensitive)")
        if not isinstance(digest, str) or not SHA256.fullmatch(digest):
            raise ValueError("invalid SHA-256 pin")
        if type(size) is not int or not 1 <= size <= MAX_PACKAGE:
            raise ValueError("package byte size is out of bounds")
        if kind == "native" and (
            type(package["abi"]) is not int or type(native_abi) is not int
            or native_abi < 1 or native_abi != package["abi"]
        ):
            raise ValueError("native ABI pin must match an explicit positive --native-abi")
        ids.add(name.casefold())
        paths.add(file.casefold())
        total += size
        if total > MAX_TOTAL:
            raise ValueError("total locked artifact size exceeds the 512 MiB cap")
    return lock["plugins"], hashlib.sha256(raw).hexdigest()


def cache_directory(path):
    path = Path(path)
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise ValueError("artifact cache must be a real directory")
    return path.resolve(strict=True)


def check_artifact(package, source, dest=None):
    expected_size = package["size"]
    digest = hashlib.sha256()
    with regular_file(source) as (stream, opened):
        if opened.st_size != expected_size:
            raise ValueError(f"size mismatch: {source.name}")
        with (dest.open("xb") if dest is not None else nullcontext()) as target:
            remaining = expected_size
            while remaining:
                block = stream.read(min(1024 * 1024, remaining))
                if not block:
                    raise ValueError(f"size changed: {source.name}")
                digest.update(block)
                if target is not None:
                    target.write(block)
                remaining -= len(block)
            if stream.read(1):
                raise ValueError(f"size changed: {source.name}")
            if digest.hexdigest() != package["sha256"]:
                raise ValueError(f"SHA-256 mismatch: {source.name}")
            if target is not None:
                target.flush()
                os.fsync(target.fileno())


def check_all(packages, lock_hash, cache, dest=None):
    for package in packages:
        file = package["file"]
        check_artifact(package, cache / file, None if dest is None else dest / file)
    return {
        "format": 1,
        "packages": len(packages),
        "bytes": sum(package["size"] for package in packages),
        "lock_sha256": lock_hash,
        "files": packages,
        "updatable_live": False,
    }


def verify(lock, cache, native_abi=None):
    packages, lock_hash = load_lock(Path(lock), native_abi)
    return check_all(packages, lock_hash, cache_directory(cache))


def stage(lock, cache, destination, native_abi=None):
    cache = cache_directory(cache)
    requested = Path(destination).absolute()
    dest = requested.parent.resolve(strict=True) / requested.name
    if dest.is_relative_to(cache) or cache.is_relative_to(dest):
        raise ValueError("cache and staging destination must be separate")
    if os.path.lexists(dest):
        raise FileExistsError(dest)
    packages, lock_hash = load_lock(Path(lock), native_abi)
    with tempfile.TemporaryDirectory(prefix=".sculith-plugin-plan-", dir=dest.parent) as tmp:
        temp = Path(tmp)
        artifacts = temp / "artifacts"
        artifacts.mkdir(mode=0o700)
        report = check_all(packages, lock_hash, cache, artifacts)
        receipt = temp / "receipt.json"
        receipt.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        # Exclusive directory creation is the no-clobber boundary. The
        # receipt is published last; never use a directory without it.
        dest.mkdir(mode=0o700)
        artifacts.rename(dest / "artifacts")
        receipt.rename(dest / "receipt.json")
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="mode", required=True)
    for mode in ("verify", "stage"):
        sub = commands.add_parser(mode)
        sub.add_argument("lock", type=Path)
        sub.add_argument("cache", type=Path)
        sub.add_argument("--native-abi", type=int)
        if mode == "stage":
            sub.add_argument("destination", type=Path)
    args = parser.parse_args()
    try:
        if args.mode == "verify":
            report = verify(args.lock, args.cache, args.native_abi)
        else:
            report = stage(args.lock, args.cache, args.destination, args.native_abi)
    except (OSError, ValueError, RecursionError) as error:
        print(f"plugin plan: {error}", file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
