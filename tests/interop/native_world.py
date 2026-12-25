"""Save and reopen an independent world from a native plugin."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from shared_resources import stop_server, write_engine_settings


def run_session(server, root, phase, marker, commands=()):
    env = dict(os.environ, NO_COLOR="1", RUST_LOG="info", SCULITH_INTEROP_NATIVE_WORLD=phase)
    log = root / f"server-{phase}.log"

    def read_log():
        return log.read_text(encoding="utf-8", errors="replace")

    with log.open("w", encoding="utf-8") as output:
        process = subprocess.Popen(
            [server, "--offline"], cwd=root, env=env, stdin=subprocess.PIPE,
            stdout=output, stderr=subprocess.STDOUT, encoding="utf-8",
        )

        def expect(*messages):
            deadline = time.monotonic() + 60
            while True:
                logs = read_log()
                if all(message in logs for message in messages):
                    return
                if process.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError(f"Native world {phase} missing {messages!r}:\n{logs}")
                time.sleep(0.1)

        try:
            expect(marker, "Server is now running")
            for command, answer in commands:
                process.stdin.write(f"{command}\n")
                process.stdin.flush()
                expect(answer)
        finally:
            stop_server(process)

    logs = read_log()
    assert process.returncode == 0 and "The server has stopped." in logs, (
        f"Native world {phase} exit code {process.returncode}:\n{logs}"
    )


def main():
    server, plugin = (Path(path).resolve(strict=True) for path in sys.argv[1:])
    if os.name != "nt":
        import resource

        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))

    with tempfile.TemporaryDirectory(prefix="sculith-native-world-") as directory:
        root = Path(directory)
        (root / "plugins").mkdir()
        shutil.copy2(plugin, root / "plugins" / plugin.name)
        settings = {
            ("", "default_level_name"): '"world"',
            ("", "allow_nether"): "false",
            ("", "allow_end"): "false",
            ("networking.java", "enabled"): "false",
            ("networking.bedrock", "enabled"): "false",
            ("world", "generator"): '"flat"',
            ("update_checker", "enabled"): "false",
            ("plugins.overrides.sculith-interop-connections", "allow_unsigned"): "true",
        }
        write_engine_settings(root / "server.properties", settings)

        commands = [
            # On Windows this deactivates the plugin while the DLL remains loaded.
            ("plugin unload sculith-interop-connections",
             "Plugin sculith-interop-connections unloaded successfully"),
            ("save-all flush", "Saved the game"),
        ]
        run_session(server, root, "1", "PROBE_NATIVE_WORLD_READY", commands)
        named_metadata = root / "world" / "interop-native-world" / "level.dat"
        assert named_metadata.is_file(), f"Missing native world metadata after save: {named_metadata}"
        run_session(server, root, "restore", "PROBE_NATIVE_WORLD_RESTORED", commands)

        settings["plugins.overrides.sculith-interop-connections", "enabled"] = "false"
        write_engine_settings(root / "server.properties", settings)
        run_session(server, root, "disabled", "is disabled in configuration, skipping")

    print("NATIVE_WORLD_RESTART_PASS launches=3 clean_saves=2 primary_keep_inventory=false named_keep_inventory=true")


if __name__ == "__main__":
    main()
