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

        def expect(*messages, start=0):
            deadline = time.monotonic() + 60
            while True:
                logs = read_log()[start:]
                if all(message in logs for message in messages):
                    return
                if process.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError(f"Native world {phase} missing {messages!r}:\n{logs}")
                time.sleep(0.1)

        try:
            expect(marker, "Server is now running")
            for command, answer in commands:
                start = len(read_log())
                process.stdin.write(f"{command}\n")
                process.stdin.flush()
                expect(answer, start=start)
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

        name = "sculith-interop-connections"
        # On Windows this deactivates the plugin while the DLL remains loaded.
        unload = (f"plugin unload {name}", f"Plugin {name} unloaded successfully")
        save = ("save-all flush", "Saved the game")
        run_session(server, root, "1", "PROBE_NATIVE_WORLD_READY", [unload, save])
        named_metadata = root / "world" / "interop-native-world" / "level.dat"
        assert named_metadata.is_file(), f"Missing native world metadata after save: {named_metadata}"

        shutil.copy2(plugin, root / plugin.name)
        outside = "There is no plugin file with this name in the plugins folder"
        run_session(server, root, "restore", "PROBE_NATIVE_WORLD_RESTORED", [
            (f"plugin load {plugin.name}", f"Plugin {name} is already loaded"),
            unload,
            (f'plugin load "../{plugin.name}"', outside),
            (f'plugin load "{(root / plugin.name).as_posix()}"', outside),
            (f"plugin load {plugin.name}", f"Plugin {name} loaded successfully"),
            (f"plugin load {plugin.stem}", f"Plugin {name} is already loaded"),
            ("plugins", "Plugins (1)"),
            unload,
            ("plugins", "No plugins are loaded on the server."),
            save,
        ])

        settings["plugins.overrides.sculith-interop-connections", "enabled"] = "false"
        write_engine_settings(root / "server.properties", settings)
        run_session(server, root, "disabled", "is disabled in configuration, skipping", [
            (f"plugin load {plugin.name}", "is disabled in configuration"),
        ])

    print("NATIVE_WORLD_RESTART_PASS launches=3 clean_saves=2 primary_keep_inventory=false named_keep_inventory=true")


if __name__ == "__main__":
    main()
