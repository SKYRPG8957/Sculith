"""Verify both editions' survival damage and saturation in one full-pack world."""
import argparse
from collections import Counter
from contextlib import closing, contextmanager
from pathlib import Path
import re
import subprocess
import tempfile

from full_pack_damage import BLASTS, Survivor, detonate, falls
from full_pack_encounters import NAME, PROTOCOL, Observer, dragon
from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import free_port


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


def shared_blasts(viewer, transcript, protocol):
    viewer.fill("overworld", (2, 195, 6), (13, 195, 10), "obsidian")
    for name in (NAME, "SurvivalBedrock"):
        command(viewer.process, f"attribute {name} minecraft:max_health base set 100")
    viewer.query("tick freeze", "The game is frozen")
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


def damage(viewer, bedrock, transcript, protocol):
    wait(bedrock, transcript, f"FALL_READY protocol={protocol}", seconds=45)
    viewer.query(f"tp {NAME} 6.5 100 8.5", "Teleported")
    command(viewer.process, "gamemode survival SurvivalBedrock")
    viewer.query("tp SurvivalBedrock 8.5 100 8.5", "Teleported")
    viewer.pump(0.8)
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
    shared_blasts(viewer, transcript, protocol)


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


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("probe", type=Path)
    cli.add_argument("protocol", type=int, choices=(2225, 2259))
    cli.add_argument("--end-simulation", type=int, choices=(4, 9), help="Observe the End fight on both clients")
    options = cli.parse_args()
    end = options.end_simulation
    probe = options.probe.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cross-survival-") as tmp:
        root = Path(tmp)
        log = root / "server.log"
        java, port = free_port(), free_port()
        while port == java:
            port = free_port()
        setup(root, java, {
            ("", "default_gamemode"): '"Survival"', ("", "force_gamemode"): "true",
            ("", "allow_end"): "true" if end else "false",
            ("world", "generator"): '"normal"' if end else '"flat"',
            ("networking.java", "view_distance"): "9" if end else "2",
            ("networking.java", "simulation_distance"): str(end or 2),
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
            if end:
                settings.write("generate-structures=true\n")
        client = Observer if end else Survivor
        with running(options.server, root, log) as process, closing(client(java, process, log)) as viewer:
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
            with connected(root, port, probe, "--survival") as (bedrock, transcript):
                damage(viewer, bedrock, transcript, options.protocol)
        print(f"SURVIVAL_PARITY_PASS java={PROTOCOL} bedrock={options.protocol}")


if __name__ == "__main__":
    main()
