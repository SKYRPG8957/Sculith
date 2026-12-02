"""Open and generate a world from a native plugin during server startup."""

import os
from pathlib import Path
import resource
import shutil
import subprocess
import sys
import tempfile
import time

from shared_resources import configure, stop_server


def main():
    server, plugin = (Path(path).resolve() for path in sys.argv[1:])
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    env = dict(os.environ, NO_COLOR="1", RUST_LOG="info", SCULITH_INTEROP_NATIVE_WORLD="1")
    with tempfile.TemporaryDirectory(prefix="sculith-native-world-") as directory:
        root = Path(directory)
        (root / "plugins").mkdir()
        shutil.copy2(plugin, root / "plugins" / plugin.name)
        subprocess.run([server, "--init-settings"], cwd=root, env=env, check=True, timeout=20)
        config = root / "sculith.toml"
        configure(config, {
            ("", "allow_nether"): "false",
            ("", "allow_end"): "false",
            ("networking.java", "enabled"): "false",
            ("networking.bedrock", "enabled"): "false",
            ("world", "generator"): '"flat"',
        })
        with config.open("a") as output:
            output.write("\n[plugins.overrides.sculith-interop-connections]\nallow_unsigned=true\n")

        log = root / "server.log"
        with log.open("w") as output:
            process = subprocess.Popen(
                [server, "--offline"], cwd=root, env=env, stdin=subprocess.PIPE,
                stdout=output, stderr=subprocess.STDOUT, text=True,
            )
            def expect(*messages):
                deadline = time.monotonic() + 60
                while True:
                    logs = log.read_text()
                    if all(message in logs for message in messages):
                        return
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise AssertionError(f"Missing {messages!r} in server log:\n{logs}")
                    time.sleep(0.1)

            try:
                expect("PROBE_NATIVE_WORLD_READY", "Server is now running")
                process.stdin.write("plugin unload sculith-interop-connections\n")
                process.stdin.flush()
                expect("Plugin sculith-interop-connections unloaded successfully")
                process.stdin.write("save-all flush\n")
                process.stdin.flush()
                expect("Saved the game")
            finally:
                stop_server(process)
        logs = log.read_text()
        assert process.returncode == 0 and "The server has stopped." in logs, logs
    print("PASS: generated and saved a native plugin world across plugin unload")


if __name__ == "__main__":
    main()
