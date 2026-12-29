"""Check OP grants, session continuity and intro navigation with an offline Bedrock probe."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

from prepare_flat import command, running, wait
from shared_resources import enable_fixture_modules, free_port, write_engine_settings


def expected_choices(full_pack):
    if not full_pack:
        return {"items": ["arrow"], "blocks": ["stone"], "entities": ["arrow", "zombie"], "biomes": ["plains"]}
    path = Path(__file__).resolve().parents[2] / "assets/bedrock/26_70.json"
    palette = json.loads(path.read_bytes())
    items = [name for name, data in palette.items() if "legacy" in data]
    blocks = [name for name, data in palette.items() if "legacy_block" in data]
    if len(items) != 28 or len(blocks) != 25:
        raise ValueError("unexpected winter registry fixture")
    # Confirm that adding Bedrock spellings never removes the shared IDs.
    return {
        "items": [*items, "cobweb", "web", "empty_map", "map", "snow_layer", "snow"],
        "blocks": [*blocks, "cobweb", "web", "standing_sign", "oak_sign", "nether_brick", "nether_bricks"],
        "entities": ["ice_ball", "frostbite", "ender_crystal", "end_crystal", "tropicalfish", "tropical_fish"],
        "biomes": ["ice_caves"],
    }


def session(server, probe, root, port, server_log, phase, choices):
    client_log = root / f"{phase}.log"
    offset = server_log.stat().st_size
    revoked = phase in ("deop-rejoin", "deop-restart")
    mode = "--op-revoked" if revoked else f"--op-{phase}"
    with client_log.open("w") as output, subprocess.Popen(
        [probe, f"http://127.0.0.1:{port}", mode],
        stdout=output, stderr=subprocess.STDOUT, cwd=root,
        env={**os.environ, "SCULITH_OP_CHOICES": json.dumps(choices)},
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
                if phase == "first":
                    wait(server, server_log, "executed command /execute as @s at @s run gamemode creative @s", offset, 10)
                    print("OP_CHAIN_PASS", flush=True)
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


def launch(server, probe, root, port, choices, phases):
    path = root / f"server-{phases[0]}.log"
    with running(server, root, path) as process:
        for phase in phases:
            session(process, probe, root, port, path, phase, choices)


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
        if transcript.count("OP_CHOICES ") < sum(expected):
            raise ValueError(f"{phase}: missing operator completion checks")
        if states != expected:
            raise ValueError(f"{phase}: unexpected command catalog transitions {states}")
    # The last tested intro fixture supplied 13 member and 98 operator commands.
    if reference[False][0] < 13 or reference[True][0] < 98:
        raise ValueError(f"fewer commands than the intro fixture baseline: {reference}")
    print(f"OP_CATALOG_PASS member={reference[False][0]} operator={reference[True][0]} "
          "matching_op_catalogs=3 matching_member_catalogs=4", flush=True)


def section_fill(server, probe, root, port, full_pack):
    # Only this disposable copy loses its intro plugin. A packet observer
    # would deliberately route all edits through individual UpdateBlock sends.
    (root / "plugins/sculith-intro.wasm").unlink()
    path = root / "server-section-fill.log"
    client_log = root / "section-fill.log"
    args = [probe, f"http://127.0.0.1:{port}", "--section-fill"]
    if full_pack:
        args.append("--beacon")
    with running(server, root, path) as process, client_log.open("w") as output, subprocess.Popen(
        args,
        stdout=output, stderr=subprocess.STDOUT, cwd=root,
    ) as client:
        def check(line, marker):
            offset = path.stat().st_size
            command(process, line)
            wait(process, path, marker, offset, 15, interval=0.001)
            return offset

        def game_time():
            offset = check("time query gametime", "The game time is ")
            match = re.search(rb"The game time is (\d+)", path.read_bytes()[offset:])
            if not match:
                raise RuntimeError("missing game time")
            return int(match[1])

        try:
            wait(client, client_log, "SECTION_READY ")
            wait(process, path, "SectionProbe joined the game", seconds=15)
            ready = re.search(r"^SECTION_READY protocol=(2225|2259) x=(-?\d+) y=(-?\d+) z=(-?\d+)$",
                              client_log.read_text(), re.MULTILINE)
            if not ready:
                raise RuntimeError("missing Bedrock section coordinates")
            protocol, x, y, z = map(int, ready.groups())
            start = f"{x} {y} {z}"
            end = f"{x + 15} {y + 15} {z + 15}"
            first_tick = last_tick = game_time()
            for material, mode in (("stone", "creative"), ("air", "survival")):
                started = time.monotonic_ns()
                check(f"fill {start} {end} minecraft:{material}", "Successfully filled 4096 block(s)")
                elapsed = (time.monotonic_ns() - started) / 1e6
                print(f"SECTION_RESULT protocol={protocol} material={material} blocks=4096 "
                      f"console_ms={elapsed:.3f}", flush=True)

                # Compare every adjacent pair on all three axes. With the corner
                # check below this proves the entire section has the target state.
                for dx, dy, dz in ((1, 0, 0), (0, 1, 0), (0, 0, 1)):
                    last = f"{x + 15 - dx} {y + 15 - dy} {z + 15 - dz}"
                    shifted = f"{x + dx} {y + dy} {z + dz}"
                    check(f"execute if blocks {start} {last} {shifted} all run time query gametime",
                          "The game time is ")
                # Wait for normal tick progress without imposing a fill speed target.
                deadline = time.monotonic() + 10
                while (now := game_time()) <= last_tick:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("game time stopped during section fill")
                    time.sleep(0.01)
                last_tick = now
                # An ordered packet on the same connection catches trailing duplicates.
                command(process, f"execute if block {start} minecraft:{material} run gamemode {mode} SectionProbe")
                wait(client, client_log, f"SECTION_RECEIVED material={material} primary=4096 extra=4096 ",
                     seconds=20)
            if full_pack:
                # Keep the four-tier base in the verified column with clear sky above it.
                bx, bz = x + 8, z + 8
                check(f"fill {bx-4} {y-4} {bz-4} {bx+4} {y-1} {bz+4} minecraft:iron_block",
                      "Successfully filled 324 block(s)")
                command(process, f"setblock {bx} {y} {bz} minecraft:beacon")
                check(f"execute if block {bx} {y} {bz} minecraft:beacon run time query gametime",
                      "The game time is ")
                command(process, f"tp SectionProbe {bx + 0.5} {y} {bz - 1.5}")
                wait(client, client_log, "BEACON_AT ", seconds=20)
                command(process, "give SectionProbe minecraft:emerald 2")
                wait(client, client_log, f"BEDROCK_BEACON_PASS protocol={protocol} ", seconds=30)
            if client.wait(timeout=10):
                raise RuntimeError("Bedrock section fill failed")
            wait(process, path, "SectionProbe left the game", seconds=15)
            print(f"SECTION_FILL_PASS protocol={protocol} ticks={first_tick}..{last_tick}", flush=True)
        finally:
            if client.poll() is None:
                client.kill()
                client.wait()
            print(client_log.read_text(encoding="utf-8", errors="replace")[-2400:], flush=True)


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
        choices = expected_choices(options.full_pack)
        launch(server, probe, root, port, choices, ("first", "rejoin"))
        launch(server, probe, root, port, choices, ("restart", "deop-rejoin"))
        launch(server, probe, root, port, choices, ("deop-restart",))
        verify_catalogs(root)
        print(f"OP_INTRO_PASS full={options.full_pack} logins=5 fresh_forms=4 repeat_forms=0 commands=3 deop=1 denied=2", flush=True)
        section_fill(server, probe, root, port, options.full_pack)


if __name__ == "__main__":
    main()
