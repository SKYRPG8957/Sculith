"""Verify survival damage, portal travel and the End fight on both editions."""
import argparse
from collections import Counter
from contextlib import closing, contextmanager
from pathlib import Path
import math
import re
import subprocess
import tempfile

from full_pack_damage import BLASTS, Survivor, detonate, falls, regeneration
from full_pack_encounters import NAME, PROTOCOL, Observer, dragon, portals
from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import edition_ports


def health(viewer, expected):
    result = viewer.query("data get entity SurvivalBedrock Health 1000", r"after scale factor of 1000\.00 is (\d+)")
    assert int(result[1]) == round(expected * 1000), (expected, result[1])


def hunger(viewer, bedrock, transcript, protocol):
    offset = transcript.stat().st_size
    command(viewer.process, "effect give SurvivalBedrock minecraft:hunger 30 255")
    viewer.wait_for(lambda: re.search(rb"food=(?:[0-9]|1[0-9]) saturation=0\n",
                                      transcript.read_bytes()[offset:]), "Bedrock did not become hungry")
    command(viewer.process, "effect clear SurvivalBedrock minecraft:hunger")
    offset = transcript.stat().st_size
    command(viewer.process, "effect give SurvivalBedrock minecraft:saturation 1 255")
    wait(bedrock, transcript, " food=20 saturation=20\n", offset, 5)
    print(f"BEDROCK_SATURATION protocol={protocol} food=20 saturation=20")


def blast_effects(viewer, transcript, offset, kind, protocol):
    # A later teleport fences the ordered Bedrock stream so a duplicate event
    # cannot slip past the check as soon as the first sound arrives.
    mark = transcript.stat().st_size
    viewer.query("tp SurvivalBedrock 4.5 196 8.5", "Teleported")
    viewer.wait_for(lambda: b"FALL_POS mode=2 " in transcript.read_bytes()[mark:], ("blast boundary", kind))
    events = [line for line in transcript.read_bytes()[offset:].decode().splitlines()
              if line.startswith("BLAST_EVENT ")]
    # Primed TNT detonates one sixteenth of its height above its feet.
    y = 196 + (0.98 / 16 if kind == "tnt" else 0)
    pos = f"8.500,{y:.3f},8.500"
    assert events == [
        f"BLAST_EVENT particles=2025 data=0 xyz={pos}",
        f"BLAST_EVENT sound=explode data=-1 global=false xyz={pos}",
    ], (kind, events)
    print(f"BEDROCK_BLAST_EFFECTS protocol={protocol} kind={kind} particles=2025 sound=explode xyz={pos}")


def shared_effect_expiry(viewer, transcript, protocol):
    players = (NAME, "SurvivalBedrock")
    command(viewer.process, "effect clear @a")
    viewer.recover((10.5, 196.0, 8.5))
    command(viewer.process, "effect give SurvivalBedrock minecraft:instant_health 1 7 true")
    viewer.query("tp SurvivalBedrock 6.5 196 8.5", "Teleported")
    viewer.pump(0.2)
    viewer.sprint(24)
    assert viewer.hp() == 100
    health(viewer, 100)

    for target in players:
        viewer.query(f"effect give {target} minecraft:resistance 1 4 true", "Applied effect")
    viewer.sprint(19)
    for target in players:
        viewer.query(f"data get entity {target} active_effects[0].duration 1",
                     r"after scale factor of 1\.00 is 1\b")
    viewer.sprint(1)
    offset = transcript.stat().st_size
    for target in players:
        viewer.query(f"damage {target} 4 minecraft:generic", "Applied 4 damage")
    viewer.sprint(1)
    assert viewer.hp() == 96
    health(viewer, 96)
    viewer.wait_for(lambda: b"PLAYER_HEALTH trial=3 value=96 " in transcript.read_bytes()[offset:],
                    "Bedrock health after Resistance expired")
    print(f"SHARED_EFFECT_EXPIRY protocol={protocol} duration=20 health=96", flush=True)


def shared_blasts(viewer, transcript, protocol, check_effects=False):
    viewer.fill("overworld", (2, 195, 6), (13, 195, 10), "obsidian")
    for name in (NAME, "SurvivalBedrock"):
        command(viewer.process, f"attribute {name} minecraft:max_health base set 100")
    viewer.query("tick freeze", "The game is frozen")
    shared_effect_expiry(viewer, transcript, protocol)
    for kind, distance, nbt, expected in BLASTS:
        # Place the two players symmetrically around one explosion.
        viewer.recover((8.5 + distance, 196.0, 8.5))
        command(viewer.process, "effect give SurvivalBedrock minecraft:instant_health 1 7 true")
        viewer.query(f"tp SurvivalBedrock {8.5 - distance} 196 8.5", "Teleported")
        viewer.pump(0.2)
        viewer.sprint(24)
        assert viewer.hp() == 100
        health(viewer, 100)
        offset = transcript.stat().st_size
        detonate(viewer, kind, nbt)
        java = round(100 - viewer.hp(), 3)
        health(viewer, 100 - expected)
        assert java == expected, (kind, java, expected)

        def received_damage():
            values = re.findall(rb"PLAYER_HEALTH trial=3 value=([\d.]+) ", transcript.read_bytes()[offset:])
            return any(abs(100 - float(v) - expected) < 0.0011 for v in values)

        viewer.wait_for(received_damage, ("Bedrock explosion damage", kind, expected))
        if check_effects:
            blast_effects(viewer, transcript, offset, kind, protocol)
        print(f"SHARED_BLAST protocol={protocol} kind={kind} damage={java}")


@contextmanager
def connected(root, port, probe, mode):
    transcript = root / "bedrock.log"
    with transcript.open("w") as out, subprocess.Popen(
        [probe, f"http://127.0.0.1:{port}", mode], cwd=root, stdin=subprocess.PIPE, text=True,
        stdout=out, stderr=subprocess.STDOUT,
    ) as bedrock:
        try:
            yield bedrock, transcript
            bedrock.stdin.write("x\n")
            bedrock.stdin.flush()
            status = bedrock.wait(timeout=5)
            assert status == 0, ("Bedrock probe exit", status)
        except BaseException:
            if bedrock.poll() is None:
                bedrock.terminate()
            print(transcript.read_text(errors="replace")[-2000:], flush=True)
            raise


def damage(viewer, bedrock, transcript, protocol, check_effects=False):
    wait(bedrock, transcript, f"FALL_READY protocol={protocol}", seconds=45)
    viewer.query(f"tp {NAME} 6.5 100 8.5", "Teleported")
    command(viewer.process, "gamemode survival SurvivalBedrock")
    viewer.query("tp SurvivalBedrock 8.5 100 8.5", "Teleported")
    viewer.pump(0.8)
    start = transcript.stat().st_size
    regeneration(viewer, "SurvivalBedrock", lambda: re.findall(
        rb"PLAYER_HEALTH trial=0 value=([0-9.]+) ", transcript.read_bytes()[start:]))
    for trial, height in enumerate((4, 10, 22), 1):
        command(viewer.process, "effect give SurvivalBedrock minecraft:instant_health 1 7 true")
        viewer.pump(0.35)
        health(viewer, 20)
        offset = transcript.stat().st_size
        viewer.query(f"tp SurvivalBedrock 8.5 {100 + height} 8.5", "Teleported")
        wait(bedrock, transcript, f"LANDED height={height} ", offset, 8)
        expected = 20 - (height - 3)
        wait(bedrock, transcript, f"PLAYER_HEALTH trial={trial} value={expected} ", offset, 5)
        health(viewer, expected)
        viewer.query("data get entity SurvivalBedrock Pos[1] 1", r"after scale factor of 1\.00 is 100\b")
        print(f"BEDROCK_FALL protocol={protocol} height={height} health={expected} damage={20 - expected}")
        viewer.pump(0.65)
    hunger(viewer, bedrock, transcript, protocol)
    shared_blasts(viewer, transcript, protocol, check_effects)


def end_fight(viewer, bedrock, transcript, protocol):
    wait(bedrock, transcript, f"RECONNECT_BEDROCK_READY protocol={protocol}", seconds=45)

    def join():
        command(viewer.process, "gamemode creative HandoffBedrock")
        viewer.query("execute in minecraft:the_end run tp HandoffBedrock 6.5 69 1.5", "Teleported")
        wait(bedrock, transcript, "END_DIMENSION 2", seconds=30)
        viewer.query("execute in minecraft:the_end positioned 6 69 0 if entity "
                     "@a[name=HandoffBedrock,distance=..2]", "Test passed")

    dragon(viewer, join)

    def shared_actors():
        assert bedrock.poll() is None, "Bedrock left during the fight"
        actors = {}
        # Compare actor identities, including the projectiles that have since despawned.
        for kind, runtime in re.findall(r"^END_ACTOR minecraft:(\w+) (\d+)$", transcript.read_text(), re.M):
            actors[int(runtime)] = "end_crystal" if kind == "ender_crystal" else kind
        return actors == viewer.actors

    viewer.wait_for(shared_actors, "different End actors on Java and Bedrock")
    sounds = transcript.read_text().splitlines()
    assert "END_SOUND mob.enderdragon.growl" in sounds
    counts = Counter(viewer.actors.values())
    print(f"SHARED_END java={PROTOCOL} bedrock={protocol} matching_ids={len(viewer.actors)} "
          f"crystals={counts['end_crystal']} fireballs={counts['dragon_fireball']} "
          f"clouds={counts['area_effect_cloud']} perched={viewer.breaths} "
          f"growls={sounds.count('END_SOUND mob.enderdragon.growl')} "
          f"shots_in_range={sounds.count('END_SOUND mob.ghast.fireball')}")


class BedrockTraveller:
    def __init__(self, viewer, bedrock, log, protocol):
        self.viewer, self.bedrock, self.log = viewer, bedrock, log
        wait(bedrock, log, f"RECONNECT_BEDROCK_READY protocol={protocol}", seconds=45)
        command(viewer.process, "gamemode survival HandoffBedrock")
        for effect, level in (("resistance", 4), ("fire_resistance", 0), ("water_breathing", 0)):
            viewer.query(f"effect give HandoffBedrock minecraft:{effect} infinite {level} true", "Applied effect")

    def position(self, dimension, pos):
        self.viewer.query("data get entity HandoffBedrock Dimension", f'"minecraft:{dimension}"')
        self.viewer.query(f"execute in minecraft:{dimension} run tp HandoffBedrock "
                          + " ".join(map(str, pos)), "Teleported")

    def cross(self, source, target, contact, java):
        mark = self.log.stat().st_size
        self.position(source, contact)
        dim = {"overworld": 0, "the_nether": 1}[target]
        terrain = f"RECONNECT_BEDROCK_TERRAIN dim={dim}"
        wait(self.bedrock, self.log, terrain, mark, 30)
        text = self.log.read_bytes()[mark:].decode()
        match = re.search(rf"RECONNECT_BEDROCK_DIMENSION dim={dim} xyz=([-0-9.]+),([-0-9.]+),([-0-9.]+)", text)
        assert match is not None, text[-500:]
        pos = tuple(map(float, match.groups()))
        # ChangeDimension carries feet, MovePlayer carries the standing eye position.
        moved = re.search(r"RECONNECT_BEDROCK_MOVED xyz=([-0-9.]+),([-0-9.]+),([-0-9.]+)", text[match.end():])
        assert moved is not None, text[-500:]
        x, eye, z = map(float, moved.groups())
        assert math.dist(pos, (x, eye - 1.62, z)) < 0.01, (pos, moved[0])
        chunk = re.search(rf"{terrain} x=(-?\d+) z=(-?\d+) sections=(\d+) bytes=(\d+)", text)
        assert chunk is not None, text[-500:]
        cx, cz, sections, size = map(int, chunk.groups())
        assert (cx, cz) == (math.floor(pos[0] / 16), math.floor(pos[2] / 16))
        assert sections and size, (target, pos, sections, size)
        assert math.dist(pos, java) < 0.05, (target, pos, java, text[-500:])
        self.viewer.query("data get entity HandoffBedrock Dimension", f'"minecraft:{target}"')
        self.viewer.query(f"execute in minecraft:{target} positioned " + " ".join(map(str, java))
                          + " if entity @a[name=HandoffBedrock,distance=..0.1]", "Test passed")
        print(f"BEDROCK_PORTAL dim={dim} target={pos} chunk={cx},{cz} sections={sections} bytes={size}", flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("probe", type=Path)
    cli.add_argument("protocol", type=int, choices=(2225, 2259))
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument("--check-blast-effects", action="store_true",
                      help="Require one Bedrock explosion particle event and sound per damage test")
    mode.add_argument("--portal-pairs", type=int, nargs="+", choices=range(1, 17),
                      help="Send both players through these numbered portal pairs in order")
    mode.add_argument("--end-simulation", type=int, choices=(4, 9), help="Observe the End fight on both clients")
    options = cli.parse_args()
    end = options.end_simulation
    pairs = options.portal_pairs
    java_distance = 4 if pairs else 2
    probe = options.probe.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cross-survival-") as tmp:
        root = Path(tmp)
        log = root / "server.log"
        java, port = edition_ports()
        setup(root, java, {
            ("", "default_gamemode"): '"Survival"', ("", "force_gamemode"): "true",
            ("", "allow_nether"): "true" if pairs else "false",
            ("", "allow_end"): "true" if end else "false",
            ("world", "generator"): '"normal"' if end else '"flat"',
            ("networking.java", "view_distance"): "9" if end else str(java_distance),
            ("networking.java", "simulation_distance"): str(end or java_distance),
            ("networking.bedrock", "enabled"): "true",
            ("networking.bedrock", "online_mode"): "false",
            ("networking.bedrock.authentication", "enabled"): "false",
            ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{port}"',
            ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("networking.bedrock", "view_distance"): "9" if end else "4",
            ("networking.bedrock", "simulation_distance"): str(end or 4),
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as settings:
            settings.write("level-seed=0\ndifficulty=normal\nspawn-protection=0\n")
            if end or pairs:
                settings.write("generate-structures=true\n")
        client = Observer if end or pairs else Survivor
        with running(options.server, root, log) as process, closing(client(java, process, log)) as viewer:
            if pairs:
                with connected(root, port, probe, "--watch-portals") as (bedrock, transcript):
                    traveller = BedrockTraveller(viewer, bedrock, transcript, options.protocol)
                    portals(viewer, [pair - 1 for pair in pairs], companion=traveller)
                print(f"PORTAL_PARITY_PASS java={PROTOCOL} bedrock={options.protocol} pairs={len(pairs)}")
                return
            if end:
                with connected(root, port, probe, "--watch-end") as (bedrock, transcript):
                    end_fight(viewer, bedrock, transcript, options.protocol)
                print(f"END_PARITY_PASS java={PROTOCOL} bedrock={options.protocol} simulation={end}")
                return
            command(process, f"gamemode survival {NAME}")
            command(process, "gamerule minecraft:natural_health_regeneration false")
            viewer.teleport("overworld", 8.5, 100, 8.5)
            viewer.ready("overworld", 8, 100, 8)
            falls(viewer, 1)
            probe_mode = "--check-blast-effects" if options.check_blast_effects else "--survival"
            with connected(root, port, probe, probe_mode) as (bedrock, transcript):
                damage(viewer, bedrock, transcript, options.protocol, options.check_blast_effects)
        print(f"SURVIVAL_PARITY_PASS java={PROTOCOL} bedrock={options.protocol}")


if __name__ == "__main__":
    main()
