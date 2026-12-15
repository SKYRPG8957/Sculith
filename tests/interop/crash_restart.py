"""Check a flushed block survives a forced exit and restart of a copied world."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import math
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import time

RUNNING = "Server is now running"
SAVED = "Saved the game"
STOPPED = "The server has stopped."
BLOCK = "minecraft:diamond_block"
CONFIG = """default_level_name = "world"
allow_nether = false
allow_end = false

[networking.java]
enabled = false

[networking.bedrock]
enabled = false

[networking.management]
enabled = false

[networking.query]
enabled = false

[networking.lan_broadcast]
enabled = false

[logging]
color = false

[telemetry]
enabled = false

[update_checker]
enabled = false
"""


def _plain(path):
    info = path.lstat()
    if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
        raise ValueError(f"symbolic link or reparse point in fixture: {path}")
    return info.st_mode


def _validate_tree(root):
    if not stat.S_ISDIR(_plain(root)):
        raise ValueError(f"fixture is not a directory: {root}")
    with os.scandir(root) as entries:
        for entry in entries:
            path = Path(entry.path)
            mode = _plain(path)
            if stat.S_ISDIR(mode):
                _validate_tree(path)
            elif not stat.S_ISREG(mode):
                raise ValueError(f"not a regular file in fixture: {path}")


def _tail_has(path, marker, offset=0):
    with path.open("rb") as handle:
        handle.seek(offset)
        remainder = b""
        for block in iter(lambda: handle.read(16384), b""):
            if marker in remainder + block:
                return True
            remainder = (remainder + block)[-len(marker):]
    return False


def _expect(process, log, marker, seconds, offset=0, *, phase, retry=None):
    marker = marker.encode()
    deadline = time.monotonic() + seconds
    retry_at = time.monotonic() + .2
    while True:
        if _tail_has(log, marker, offset):
            return
        now = time.monotonic()
        if process.poll() is not None or now >= deadline:
            raise RuntimeError(f"{phase}: marker not observed in {log.name} (exit {process.poll()})")
        if retry is not None and now >= retry_at:
            retry()
            retry_at = now + .2
        time.sleep(.02)


def _send(process, command):
    process.stdin.write(command + "\n")
    process.stdin.flush()


@contextmanager
def _running(binary, root, log):
    env = {key: value for key, value in os.environ.items() if not key.startswith("SCULITH_")}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root), SCULITH_NO_UPDATE="1",
               NO_COLOR="1", RUST_LOG="info")
    with log.open("x", encoding="utf-8") as output, subprocess.Popen(
        [str(binary), "--offline"], cwd=root, env=env, stdin=subprocess.PIPE,
        stdout=output, stderr=subprocess.STDOUT, text=True,
    ) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                try:
                    process.kill()
                except ProcessLookupError:
                    pass
                process.wait(timeout=10)


def _probe(process, log, coords, objective, marker, seconds, *, present, phase):
    condition = "if" if present else "unless"
    offset = log.stat().st_size
    command = f"execute {condition} block {coords} {BLOCK} run scoreboard players set {marker} {objective} 1"
    _send(process, command)
    _expect(process, log, f"for {marker} to 1", seconds, offset, phase=phase,
            retry=lambda: _send(process, command))


def _checkpoint_revisions(path):
    pattern = re.compile(rb"Recovered world checkpoint revision (\d+) in")
    with path.open("rb") as log:
        return [int(match[1]) for line in log if (match := pattern.search(line))]


def run_trial(binary, source, output, position, timeout):
    """Run a POSIX forced-exit trial. Never starts from the input fixture itself."""
    if os.name != "posix" or not math.isfinite(timeout) or not 0 < timeout <= 300:
        raise ValueError("a POSIX host and timeout in (0, 300] seconds are required")
    x, y, z = position
    if not (-29_999_984 <= x <= 29_999_984 and -64 <= y <= 319 and -29_999_984 <= z <= 29_999_984):
        raise ValueError("probe position falls outside a normal Overworld")
    _validate_tree(source)
    source = source.resolve(strict=True)
    if not (source / "level.dat").is_file():
        raise ValueError("input fixture lacks level.dat")
    binary = binary.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError("server must be a trusted executable")
    output = output.parent.resolve(strict=True) / output.name
    if output == source or source in output.parents or output in source.parents:
        raise ValueError("output and source must be separate directory trees")
    output.mkdir(mode=0o700, exist_ok=False)
    coords = " ".join(map(str, position))
    fixture = output / "world"
    local_binary = output / "sculith"
    start_log = output / "before-crash.log"
    restart_log = output / "restart.log"
    nonce = secrets.token_hex(8)
    seed_objective, restart_objective = "s" + nonce[:8], "r" + nonce[:8]
    result = {
        "status": "failed",
        "scenario": "post-confirmed-flush forced exit",
        "position": list(position),
        "probe_block": BLOCK,
        "confirmed_flush": False,
        "confirmed_restart_marker": False,
        "forced_exit_code": None,
        "restart_exit_code": None,
        "observed_checkpoint_revisions": [],
    }
    try:
        # Preserve links instead of dereferencing them. A second walk rejects
        # links that might have appeared between the initial check and the copy.
        shutil.copytree(source, fixture, symlinks=True)
        _validate_tree(fixture)
        shutil.copy2(binary, local_binary)
        with local_binary.open("rb") as handle:
            result["binary_sha256"] = hashlib.file_digest(handle, "sha256").hexdigest()
        (output / "sculith.toml").write_text(CONFIG, encoding="utf-8")

        with _running(local_binary, output, start_log) as process:
            _expect(process, start_log, RUNNING, timeout, phase="before crash")
            _send(process, f"scoreboard objectives add {seed_objective} dummy")
            _send(process, f"forceload add {x} {z}")
            _probe(process, start_log, coords, seed_objective, "CRASH_SOURCE_CLEAR_" + nonce, timeout,
                   present=False, phase="initial block")
            _send(process, f"setblock {coords} {BLOCK}")
            _probe(process, start_log, coords, seed_objective, "CRASH_SOURCE_SET_" + nonce, timeout,
                   present=True, phase="seeded block")
            offset = start_log.stat().st_size
            _send(process, "save-all flush")
            _expect(process, start_log, SAVED, timeout, offset, phase="explicit flush")
            result["confirmed_flush"] = True
            process.kill()
            result["forced_exit_code"] = process.wait(timeout=10)
            if result["forced_exit_code"] != -signal.SIGKILL:
                raise RuntimeError("forced exit: expected SIGKILL of the staged server")

        with _running(local_binary, output, restart_log) as process:
            _expect(process, restart_log, RUNNING, timeout, phase="restart")
            result["observed_checkpoint_revisions"] = _checkpoint_revisions(restart_log)
            _send(process, f"scoreboard objectives add {restart_objective} dummy")
            _send(process, f"forceload add {x} {z}")
            _probe(process, restart_log, coords, restart_objective, "CRASH_RESTART_SET_" + nonce, timeout,
                   present=True, phase="restart block")
            result["confirmed_restart_marker"] = True
            offset = restart_log.stat().st_size
            _send(process, "stop")
            result["restart_exit_code"] = process.wait(timeout=timeout)
            if result["restart_exit_code"] != 0 or not _tail_has(restart_log, STOPPED.encode(), offset):
                raise RuntimeError("restart: clean shutdown was not observed")
        result["status"] = "passed"
        return result
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        result["error"] = str(error)
        raise
    finally:
        with (output / "report.json").open("x", encoding="utf-8") as handle:
            json.dump(result, handle, indent=2)
            handle.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=Path, help="trusted local Sculith executable")
    parser.add_argument("--fixture", required=True, type=Path, help="prepared and stopped test save")
    parser.add_argument("--output", required=True, type=Path, help="new directory for staged files and raw evidence")
    parser.add_argument("--fixture-stopped", required=True, action="store_true",
                        help="confirm no process is editing or running the test fixture")
    parser.add_argument("--position", nargs=3, type=int, default=(0, -60, 0), metavar=("X", "Y", "Z"))
    parser.add_argument("--timeout", type=float, default=60, help="seconds per startup, command or shutdown")
    args = parser.parse_args()
    try:
        run_trial(args.server, args.fixture, args.output, args.position, args.timeout)
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"crash trial failed: {error}", file=sys.stderr)
        return 1
    print(f"crash trial passed; evidence: {args.output / 'report.json'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
