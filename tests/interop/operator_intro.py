"""Check OP grants, session continuity and intro navigation with an offline Bedrock probe."""

import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

from prepare_flat import command, running, wait
from shared_resources import enable_fixture_modules, free_port, write_engine_settings


def session(server, probe, root, port, server_log, phase):
    client_log = root / f"{phase}.log"
    offset = server_log.stat().st_size
    revoked = phase in ("deop-rejoin", "deop-restart")
    mode = "--op-revoked" if revoked else f"--op-{phase}"
    with client_log.open("w") as output, subprocess.Popen(
        [probe, f"http://127.0.0.1:{port}", mode],
        stdout=output, stderr=subprocess.STDOUT, cwd=root,
    ) as client:
        try:
            if phase == "first":
                wait(client, client_log, "OP_READY_FOR_GRANT")
                command(server, "op @a")
                wait(server, server_log, "Made OpVerifier a server operator", offset, 10)
            if revoked:
                wait(client, client_log, "OP_MEMBER_COMMAND_SENT")
                # Check the result after dispatch, before changing the mode from the console.
                wait(server, server_log, "Player (OpVerifier): executed command /gamemode creative", offset, 10)
                before = server_log.stat().st_size
                command(server, "execute if entity @a[name=OpVerifier,gamemode=survival]")
                wait(server, server_log, "Test passed", before, 10)
                command(server, "gamemode adventure OpVerifier")
            else:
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


def verify_catalogs(root):
    pattern = r"^OP_CATALOG commands=(\d+) gamemode=(true|false) signature=([0-9a-f]{64})$"
    reference = {}
    for phase, expected in (
        ("first", [False, True]), ("rejoin", [True]), ("restart", [True, False]),
        ("deop-rejoin", [False]), ("deop-restart", [False]),
    ):
        transcript = (root / f"{phase}.log").read_text(encoding="utf-8")
        states = []
        for count, gamemode, digest in re.findall(pattern, transcript, re.MULTILINE):
            op = gamemode == "true"
            signature = (int(count), digest)
            if reference.setdefault(op, signature) != signature:
                raise ValueError(f"{phase}: command names or overload arities changed for op={op}")
            if not states or states[-1] != op:
                states.append(op)
        if states != expected:
            raise ValueError(f"{phase}: unexpected command catalog transitions {states}")
    # The last tested intro fixture supplied 13 member and 98 operator commands.
    if reference[False][0] < 13 or reference[True][0] < 98:
        raise ValueError(f"fewer commands than the intro fixture baseline: {reference}")
    print(f"OP_CATALOG_PASS member={reference[False][0]} operator={reference[True][0]} "
          "matching_op_catalogs=3 matching_member_catalogs=4", flush=True)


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
            ("commands", "log_console"): "true",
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
        launch(server, probe, root, port, ("restart", "deop-rejoin"))
        launch(server, probe, root, port, ("deop-restart",))
        verify_catalogs(root)
        print(f"OP_INTRO_PASS full={options.full_pack} logins=5 fresh_forms=4 repeat_forms=0 commands=3 deop=1 denied=2")


if __name__ == "__main__":
    main()
