"""Check two local starts and clean stops using one disposable flat world."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from shared_resources import stop_server, write_engine_settings
from staging_soak import ANSI, STATUS, profile_identity

LOG_LIMIT = 8 * 1024 * 1024


def run_session(executable, root, mark, hold):
    logfile = root / f"{mark}.log"
    with logfile.open("x", encoding="utf-8") as output:
        start = time.monotonic()
        server = subprocess.Popen(
            [executable, "--offline"], cwd=root, stdin=subprocess.PIPE,
            stdout=output, stderr=subprocess.STDOUT, encoding="utf-8",
            env=dict(os.environ, NO_COLOR="1", RUST_LOG="info"),
        )

        def wait(accept):
            expires = time.monotonic() + 45
            while True:
                if logfile.stat().st_size > LOG_LIMIT:
                    raise RuntimeError(f"{mark}: exceeded staging log budget")
                text = ANSI.sub("", logfile.read_text(encoding="utf-8", errors="replace"))
                if result := accept(text):
                    return result
                if time.monotonic() >= expires or server.poll() is not None:
                    raise RuntimeError(f"{mark}: {text[-2000:]}")
                time.sleep(0.1)

        def command(text):
            server.stdin.write(text + "\n")
            server.stdin.flush()

        try:
            wait(lambda text: "Server is now running" in text)
            startup = time.monotonic() - start
            time.sleep(hold)
            rss = profile_identity(server.pid)[1]
            command("tps")
            metrics = wait(lambda text: STATUS.search(text))
            command("save-all flush")
            wait(lambda text: "Saved the game" in text)
        finally:
            try:
                stop_server(server)
            finally:
                server.stdin.close()
        if server.returncode != 0 or "The server has stopped." not in logfile.read_text():
            raise RuntimeError(f"{mark}: not a confirmed graceful stop (exit {server.returncode})")
    return {"startup_s": round(startup, 3), "rss_kib": rss,
            "sampled_tps": float(metrics[1]), "sampled_mspt": float(metrics[2])}


def smoke(executable, root, hold):
    write_engine_settings(root / "server.properties", {
        ("", "default_level_name"): '"world"',
        ("", "allow_nether"): "false",
        ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "false",
        ("networking.management", "enabled"): "false",
        ("networking.query", "enabled"): "false",
        ("networking.lan_broadcast", "enabled"): "false",
        ("world", "generator"): '"flat"',
        ("update_checker", "enabled"): "false",
    })
    first = run_session(executable, root, "first", hold)
    if not list((root / "world").rglob("level.dat")):
        raise RuntimeError("missing world metadata after first clean stop")
    second = run_session(executable, root, "restart", hold)
    return {"status": "startup_restart_smoke_pass", "first": first, "restart": second,
            "hold_seconds_per_launch": hold, "connected_clients": 0}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("--hold-seconds", type=int, default=5, metavar="1..60")
    args = cli.parse_args()
    if not 1 <= args.hold_seconds <= 60:
        cli.error("hold must be between 1 and 60 seconds")
    exe = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sculith-restart-smoke-") as directory:
        result = smoke(exe, Path(directory), args.hold_seconds)
        print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
