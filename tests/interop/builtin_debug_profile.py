"""Exercise /debug start/stop against a local Sculith binary and disposable world."""

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from shared_resources import stop_server, write_engine_settings


def verify(server, root):
    write_engine_settings(root / "server.properties", {
        ("", "allow_nether"): "false",
        ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"',
        ("update_checker", "enabled"): "false",
    })
    log = root / "server.log"
    env = dict(os.environ, NO_COLOR="1", RUST_LOG="info")
    with log.open("w", encoding="utf-8") as output:
        process = subprocess.Popen(
            [server, "--offline"], cwd=root, env=env, stdin=subprocess.PIPE,
            stdout=output, stderr=subprocess.STDOUT, encoding="utf-8",
        )

        def wait_for(predicate, description):
            deadline = time.monotonic() + 60
            while True:
                log_text = log.read_text(encoding="utf-8", errors="replace")
                if predicate(log_text):
                    return log_text
                if process.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError(f"Missing {description}:\n{log_text[-4000:]}")
                time.sleep(0.05)

        def command(text):
            process.stdin.write(text + "\n")
            process.stdin.flush()

        labels = ("Coordinator work", "Effective cadence work", "Async simulation jobs")
        profiles = []
        try:
            wait_for(lambda text: "Server is now running" in text, "server readiness")
            for run in (1, 2):
                command("debug start")
                time.sleep(1.5)
                command("debug stop")
                logs = wait_for(
                    lambda text: text.count("Async simulation jobs (") >= run,
                    f"completed async job timings for capture {run}",
                )
                assert logs.count("Stopped tick profiling after ") == run
                for label in labels:
                    reports = re.findall(
                        rf"{re.escape(label)} \(([1-9][0-9]*)\): "
                        r"p50 (?:<|>=)[0-9]+ ms, p95 (?:<|>=)[0-9]+ ms, "
                        r"p99 (?:<|>=)[0-9]+ ms, max [0-9]+\.[0-9]+ ms",
                        logs,
                    )
                    assert len(reports) == run, f"Unexpected {label} reports:\n{logs[-4000:]}"
                    profiles.append((run, label, int(reports[-1])))
        finally:
            stop_server(process)

    assert process.returncode == 0, log.read_text(encoding="utf-8", errors="replace")
    print(f"BUILTIN_DEBUG_PROFILE_PASS {profiles}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sculith-debug-profile-") as directory:
        verify(Path(sys.argv[1]).resolve(strict=True), Path(directory))
