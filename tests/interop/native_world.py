"""Save and reopen an independent world from a native plugin that shares state with the server."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from shared_resources import stop_server, write_engine_settings


def run_session(server, root, phase, *markers, commands=()):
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
                logs = read_log()
                if all(message in logs[start:] for message in messages):
                    return
                if (process.poll() is not None or time.monotonic() >= deadline
                        or "PROBE_NATIVE_STATE_FAILED" in logs):
                    raise AssertionError(f"Native world {phase} missing {messages!r}:\n{logs}")
                time.sleep(0.1)

        try:
            expect(*markers, "Server is now running")
            # A previous command or startup line must not satisfy a later check.
            for command, answer in (*commands, ("save-all flush", "Saved the game")):
                start = len(read_log())
                process.stdin.write(f"{command}\n")
                process.stdin.flush()
                expect(answer, start=start)
            if phase == "restore":
                # The plugin has to reach the stop signal of the server, not its own copy.
                process.stdin.write("interop_stop\n")
                process.stdin.flush()
                process.wait(timeout=60)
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
        override = "plugins.overrides.sculith-interop-connections"
        settings = {
            ("", "default_level_name"): '"world"',
            ("", "allow_nether"): "false",
            ("", "allow_end"): "false",
            ("networking.java", "enabled"): "false",
            ("networking.bedrock", "enabled"): "false",
            ("world", "generator"): '"flat"',
            ("update_checker", "enabled"): "false",
            (override, "allow_unsigned"): "true",
        }
        write_engine_settings(root / "server.properties", settings)

        name = "sculith-interop-connections"
        active = [("plugin list", "Plugins (1)"), ("plugins", "Plugins (1)")]
        unload = [
            (f'plugin unload "{name}"', f"Plugin {name} unloaded successfully"),
            ("plugin list", "Plugins (0)"),
            ("plugins", "No plugins are loaded on the server."),
        ]
        run_session(server, root, "1", "PROBE_NATIVE_WORLD_READY", "PROBE_NATIVE_STATE_SHARED",
                    commands=[*active, *unload])
        named_metadata = root / "world" / "interop-native-world" / "level.dat"
        assert named_metadata.is_file(), f"Missing native world metadata after save: {named_metadata}"
        shutil.copy2(plugin, root / plugin.name)
        outside = "There is no plugin file with this name in the plugins folder"
        run_session(server, root, "restore", "PROBE_NATIVE_WORLD_RESTORED", "PROBE_NATIVE_STATE_SHARED", commands=[
            (f"plugin load {plugin.name}", f"Plugin {name} is already loaded"),
            *unload,
            (f'plugin load "../{plugin.name}"', outside),
            (f'plugin load "{(root / plugin.name).as_posix()}"', outside),
            (f'plugin load "{plugin.name}"', f"Plugin {name} loaded successfully"),
            (f"plugin load {plugin.stem}", f"Plugin {name} is already loaded"),
            *active,
        ])

        # The server only learns from the loaded library that this plugin is turned off.
        settings[override, "enabled"] = "false"
        write_engine_settings(root / "server.properties", settings)
        run_session(server, root, "disabled", f'Plugin "{name}" is disabled', commands=[
            (f"plugin load {plugin.name}", "is disabled in configuration"),
            ("plugin list", "Plugins (0)"),
        ])

    print("NATIVE_WORLD_RESTART_PASS launches=3 clean_saves=3 primary_keep_inventory=false named_keep_inventory=true")


if __name__ == "__main__":
    main()
