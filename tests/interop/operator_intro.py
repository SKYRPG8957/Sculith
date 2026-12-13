"""Check OP grants, session continuity and intro navigation with an offline Bedrock probe."""

import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from prepare_flat import command, running, wait
from shared_resources import enable_fixture_modules, free_port, write_engine_settings


def session(server, probe, root, port, server_log, phase):
    client_log = root / f"{phase}.log"
    offset = server_log.stat().st_size
    with client_log.open("w") as output, subprocess.Popen(
        [probe, f"http://127.0.0.1:{port}", f"--op-{phase}"],
        stdout=output, stderr=subprocess.STDOUT, cwd=root,
    ) as client:
        try:
            if phase == "first":
                wait(client, client_log, "OP_READY_FOR_GRANT")
                command(server, "op @a")
                wait(server, server_log, "Made OpVerifier a server operator", offset, 10)
            wait(client, client_log, "OP_COMMAND_APPLIED")
            # A delayed, independent server-to-client change proves the connection stayed usable.
            time.sleep(3)
            if phase == "restart":
                before = client_log.stat().st_size
                command(server, "deop OpVerifier")
                wait(client, client_log, "OP_ABILITIES operator=false member=true", before, 10)
            command(server, "gamemode survival OpVerifier")
            wait(client, client_log, "OP_CONNECTED", seconds=10)
            if client.wait(timeout=10):
                raise RuntimeError(f"Bedrock probe failed at {phase}")
            wait(server, server_log, "OpVerifier left the game", offset, 15)
        finally:
            if client.poll() is None:
                client.kill()
                client.wait()
            print(client_log.read_text(encoding="utf-8", errors="replace")[-2400:], flush=True)


def launch(server, probe, root, port, phases):
    path = root / f"server-{phases[0]}.log"
    with running(server, root, path) as process:
        for phase in phases:
            session(process, probe, root, port, path, phase)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("server", "probe", "intro"):
        parser.add_argument(key, type=Path)
    parser.add_argument("--world", type=Path, required=True)
    parser.add_argument("--full-pack", action="store_true")
    options = parser.parse_args()
    server = options.server.resolve(strict=True)
    probe = options.probe.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sculith-op-intro-") as directory:
        root = Path(directory)
        port = free_port()
        shutil.copytree(options.world, root / "world")
        (root / "plugins").mkdir()
        shutil.copyfile(options.intro, root / "plugins/sculith-intro.wasm")
        write_engine_settings(root / "server.properties", {
            ("", "allow_nether"): "false", ("", "allow_end"): "false",
            ("", "default_gamemode"): '"Survival"', ("", "force_gamemode"): "true",
            ("networking.java", "enabled"): "false",
            ("networking.bedrock", "online_mode"): "false",
            ("networking.bedrock.authentication", "enabled"): "false",
            ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{port}"',
            ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("networking.bedrock", "view_distance"): "4",
            ("networking.bedrock", "simulation_distance"): "4",
            ("world", "generator"): '"flat"', ("logging", "color"): "false",
            ("plugins.overrides.sculith-intro", "allow_unsigned"): "true",
        })
        if options.full_pack:
            enable_fixture_modules(root, "all")
        launch(server, probe, root, port, ("first", "rejoin"))
        launch(server, probe, root, port, ("restart",))
        print(f"OP_INTRO_PASS full={options.full_pack} logins=3 fresh_forms=4 repeat_forms=0 commands=3 deop=1")


if __name__ == "__main__":
    main()
