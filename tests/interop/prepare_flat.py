"""Create one stopped flat fixture for the mixed load and restart tests."""

import argparse
from contextlib import contextmanager
import os
from pathlib import Path
import subprocess
import time

from shared_resources import stop_server, write_engine_settings


def wait(process, path, marker, start=0, seconds=40, *, interval=0.05):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        data = path.read_bytes()[start:]
        if marker.encode() in data:
            return
        if process.poll() is not None:
            break
        time.sleep(interval)
    raise RuntimeError(f"missing {marker!r} in {path.name}")


def command(server, line):
    server.stdin.write(line + "\n")
    server.stdin.flush()


@contextmanager
def running(server, root, log):
    with log.open("w") as output, subprocess.Popen(
        [str(server.resolve(strict=True))], cwd=root, stdin=subprocess.PIPE,
        stdout=output, stderr=subprocess.STDOUT, text=True,
        env=dict(os.environ, SCULITH_NO_UPDATE="1", RUST_LOG="info", NO_COLOR="1"),
    ) as process:
        try:
            wait(process, log, "Server is now running", seconds=90)
            yield process
            offset = log.stat().st_size
            command(process, "save-all flush")
            wait(process, log, "Saved the game", offset, 60)
        except Exception:
            print(log.read_text(encoding="utf-8", errors="replace")[-3000:], flush=True)
            raise
        finally:
            stop_server(process)
    if process.returncode or "The server has stopped." not in log.read_text(encoding="utf-8", errors="replace"):
        raise RuntimeError(f"unclean server shutdown, see {log}")


def create(server, root):
    root.mkdir(parents=True, exist_ok=False)
    write_engine_settings(root / "server.properties", {
        ("", "default_level_name"): '"world"',
        ("", "allow_nether"): "false",
        ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"',
        ("update_checker", "enabled"): "false",
        ("logging", "color"): "false",
    })
    with running(server, root, root / "prepare.log") as process:
        command(process, "gamerule minecraft:spawn_mobs false")
    world = root / "world"
    if not (world / "level.dat").is_file():
        raise RuntimeError(f"Incomplete flat fixture, see {root}")
    return world


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("directory", type=Path, help="new directory for the stopped server and its world")
    options = parser.parse_args()
    print(create(options.server, options.directory))
