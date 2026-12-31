"""Verify Sculith pack selection, shared gameplay and saved rules in isolated worlds."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

from prepare_flat import command, running, wait
from shared_resources import enable_fixture_modules, write_engine_settings

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "packs/sculith-vanilla/sculith-vanilla.scpack"
COUNTS = re.compile(r"Sculith content: (\d+) entities, (\d+) items, (\d+) modules(?: \[([^\]]+)\])?")


def run(server, folder, argument):
    return subprocess.run(
        [server, argument],
        cwd=folder,
        env=dict(os.environ, SCULITH_NO_UPDATE="1", NO_COLOR="1"),
        input="stop\n",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )


def check(server, folder, mode):
    settings = "config-version=1\nupdate-checks=false\n"
    if mode is not None:
        settings += f"vanilla-modules={mode}\n"
    path = folder / "server.properties"
    path.write_text(settings, encoding="utf-8")
    result = run(server, folder, "--check")
    assert result.returncode == 0, result.stdout
    assert path.read_text(encoding="utf-8") == settings
    assert not (folder / "world").exists()
    match = COUNTS.search(result.stdout)
    assert match, result.stdout
    entities, items, count, names = match.groups()
    modules = set(names.split(", ")) if names else set()
    assert len(modules) == int(count)
    return int(entities), int(items), modules


def reject(server, folder, mode):
    settings = f"config-version=1\nupdate-checks=false\nvanilla-modules={mode}\n"
    (folder / "server.properties").write_text(settings, encoding="utf-8")
    for arg in ("--check", "--offline"):
        result = run(server, folder, arg)
        assert result.returncode == 1 and SOURCE.name in result.stdout, result.stdout
        assert not (folder / "world").exists(), "invalid pack reached world startup"


def verify(server, folder):
    base = check(server, folder, None)
    assert not base[2]
    reject(server, folder, "all")
    installed = folder / "packs" / SOURCE.name
    installed.parent.mkdir()
    shutil.copyfile(SOURCE, installed)
    assert check(server, folder, "none") == base
    assert check(server, folder, "pigs") == (base[0] + 1, base[1] + 3, {"pigs"})
    assert check(server, folder, "cows") == (base[0] + 1, base[1] + 4, {"cows"})
    assert check(server, folder, "pigs,cows") == (base[0] + 2, base[1] + 7, {"pigs", "cows"})
    assert check(server, folder, "entity.pig,item.leather") == (base[0] + 1, base[1] + 1, set())
    cube = check(server, folder, "magma_cube")
    assert cube == (base[0] + 1, base[1] + 2, {"magma_cube"})
    people = check(server, folder, "villagers")
    trade = check(server, folder, "villager_trading")
    assert people[0] == trade[0] == base[0] + 1 and people[1] < trade[1]
    assert trade[2] == {"villagers", "villager_trading"}
    mixed = check(server, folder, "villager_trading,magma_cube")
    assert mixed[2] == cube[2] | trade[2]
    assert check(server, folder, "entity.fox,item.diamond") == (base[0] + 1, base[1] + 1, set())
    assert check(server, folder, "mob_goat") == (base[0] + 1, base[1] + 5, {"mob_goat"})
    assert check(server, folder, "mob_breeze") == (base[0] + 3, base[1] + 3, {"mob_breeze"})
    assert check(server, folder, "farming")[0] == base[0]
    herd = check(server, folder, "livestock")
    assert herd[0] == base[0] + 8
    assert herd[2] == {"livestock", "mob_chicken", "mob_cow", "mob_goat", "mob_mooshroom",
                       "mob_pig", "mob_sheep"}
    assert check(server, folder, "livestock,mob_cow") == herd
    ice = check(server, folder, "winter")
    assert ice[2] == {"winter", "brewing", "mob_frostbite"}
    assert check(server, folder, "winter,guardians")[0] == ice[0] + 2
    maps = check(server, folder, "cartography")
    assert maps[0] == base[0] and maps[1] > base[1] and maps[2] == {"cartography"}
    assert check(server, folder, "cartography,decorations")[2] == {"cartography", "decorations"}
    excavation = check(server, folder, "archaeology")
    assert excavation[0] == base[0] and excavation[1] > base[1] and excavation[2] == {"archaeology"}
    assert check(server, folder, "archaeology,mob_sniffer")[0] == base[0] + 1
    assert check(server, folder, "fishing,mob_warden")[2] == {"fishing", "mob_warden"}
    machine = check(server, folder, "redstone")
    assert machine[0] == base[0] and machine[1] > base[1] and machine[2] == {"redstone"}
    assert check(server, folder, "redstone,mob_bee")[0] == base[0] + 1
    end = check(server, folder, "end_portal,end_cities")
    assert {"mob_ender_dragon", "ender_pearls", "mob_shulker"} <= end[2]
    raids = check(server, folder, "raids")
    assert {"raids", "villagers", "mob_pillager", "mob_vindicator", "mob_evoker",
            "mob_witch", "mob_ravager", "archery"} <= raids[2]
    assert "villager_trading" not in raids[2]
    assert check(server, folder, "raids,villager_trading")[2] == raids[2] | trade[2]
    trials = check(server, folder, "trial_chambers")
    assert {"mob_breeze", "mob_husk", "mob_silverfish", "mob_stray", "tridents"} <= trials[2]
    assert "end_portal" not in trials[2] and "trial_chambers" not in end[2]
    reject(server, folder, "mob_breez")
    reject(server, folder, "farming,farming")
    full = check(server, folder, "all")
    assert {"pigs", "cows"} <= full[2]
    assert check(server, folder, ",".join(sorted(full[2])))[0] == full[0]
    assert full == check(server, folder, None)
    for index, registry in enumerate(("entities", "items")):
        assert full[index] == len(json.loads((ROOT / f"assets/{registry}.json").read_bytes()))
    reject(server, folder, "magma_cub")
    installed.write_bytes(b"SCULITH-PACK/2\n{}")
    reject(server, folder, "auto")
    installed.unlink()
    assert check(server, folder, "auto") == base
    reject(server, folder, "villager_trading")
    print(f"PASS Sculith pack selection and world guard ({base[:2]} -> {full[:2]})")


def verify_gameplay(server, folder):
    folder.mkdir()
    write_engine_settings(folder / "server.properties", {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"', ("world", "spawn_mobs"): "false",
        ("update_checker", "enabled"): "false", ("logging", "color"): "false",
    })
    enable_fixture_modules(folder, "all")
    rule = "minecraft:max_entity_cramming"
    log = folder / "gameplay.log"
    with running(server, folder, log) as process:
        def check(line, marker):
            offset = log.stat().st_size
            command(process, line)
            try:
                wait(process, log, marker, offset, 15, interval=0.005)
                return log.read_bytes()[offset:].decode(errors="replace")
            except RuntimeError as error:
                reply = log.read_bytes()[offset:][-1200:].decode(errors="replace")
                raise AssertionError(f"{line!r} expected {marker!r}, got {reply!r}") from error

        def sprint(ticks):
            check(f"tick sprint {ticks}t", f"Tick sprint completed after {ticks} ticks (")

        def block(x, z, state):
            check(f"execute if block {x} 80 {z} minecraft:{state} run time query daytime", "The time is ")

        check(f"gamerule {rule}", "max_entity_cramming is currently set to 24")
        check(f"gamerule {rule} 0", "max_entity_cramming is now set to 0")
        command(process, "forceload add 8 8")
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            command(process, "execute if loaded 8 80 8 run time query daytime")
            if b"The time is " in log.read_bytes():
                break
            time.sleep(0.1)
        else:
            raise AssertionError("hopper chunk did not load")

        check("tick freeze", "The game is frozen")

        def number(line, prefix):
            reply = check(line, prefix)
            result = re.search(re.escape(prefix) + r"(\d+)\b", reply)
            assert result, (line, reply)
            return int(result[1])

        def age():
            return number("time query gametime", "The game time is ")

        def hopper():
            def count(y):
                return number(f"data get block 8 {y} 8 Items[0].count 1",
                              f"on block 8, {y}, 8 after scale factor of 1.00 is ")

            command(process, "setblock 8 80 8 minecraft:chest")
            command(process, "setblock 8 81 8 minecraft:hopper")
            command(process, "item replace block 8 81 8 container.0 with minecraft:stone 32")
            assert count(81) == 32
            start = age()
            # Tick 1 starts the first cycle. Keep saving enabled through the
            # initial chunk unload, where a region write used to cost transfers.
            previous = 0
            for elapsed in (80, 81, 88, 89, 160, 161, 240, 241):
                sprint(elapsed - previous)
                previous = elapsed
                moved = (elapsed + 7) // 8
                cooldown = number("data get block 8 81 8 TransferCooldown 1",
                                  "on block 8, 81, 8 after scale factor of 1.00 is ")
                actual = age() - start, count(80), count(81), cooldown
                print(f"HOPPER_RESULT ticks={actual[0]} chest={actual[1]} hopper={actual[2]} cooldown={cooldown}")
                assert actual == (elapsed, moved, 32 - moved, 8 - (elapsed - 1) % 8), actual
            print("PASS hopper transfer counts and cooldown through 241 sprint ticks")

            # The lower hopper can pull the first stone before the upper one
            # gets a chance to push. Rebuild at the same coordinates to check
            # removal and reinstallation as well as the first registration.
            transfers = []
            for order in ((122, 121), (121, 122), (122, 121)):
                command(process, "setblock 8 120 8 minecraft:chest")
                # The extra stone keeps Items[0] readable before any transfer.
                command(process, "item replace block 8 120 8 container.0 with minecraft:stone")
                for height in order:
                    command(process, f"setblock 8 {height} 8 minecraft:hopper[facing=down]")
                command(process, "item replace block 8 122 8 container.0 with minecraft:stone 3")
                assert (count(120), count(122)) == (1, 3)
                start = age()
                previous = 0
                observed = []
                for elapsed in (8, 9, 16, 17, 24, 25):
                    sprint(elapsed - previous)
                    previous = elapsed
                    assert age() - start == elapsed, (order, elapsed)
                    observed.append(count(120) - 1)
                transfers.append(observed)
                print(f"HOPPER_STACK first={order[0]} transfers={observed}")
                for height in (122, 121, 120):
                    command(process, f"setblock 8 {height} 8 minecraft:air")
            pushed = [1, 1, 2, 2, 3, 3]
            pulled = [0, 1, 1, 2, 2, 3]
            assert transfers == [pushed, pulled, pushed], transfers

        def crafter():
            # Keep one plank in the barrel so pre-craft counts are observable too.
            def planks():
                return number("data get block 12 208 8 Items[0].count 1",
                              "on block 12, 208, 8 after scale factor of 1.00 is ")

            def check_output(start, elapsed, expected):
                actual = age() - start, planks()
                assert actual == (elapsed, expected), (actual, (elapsed, expected))

            def load_log():
                command(process, "item replace block 11 208 8 container.0 with minecraft:oak_log")
                check("data get block 11 208 8 Items[0].id", "minecraft:oak_log")

            command(process, "setblock 12 208 8 minecraft:barrel")
            command(process, "item replace block 12 208 8 container.0 with minecraft:oak_planks")
            command(process, "setblock 11 208 8 minecraft:crafter[orientation=east_up]")
            load_log()
            for before in (1, 5):
                command(process, "setblock 10 208 8 minecraft:redstone_block")
                start = age()
                check_output(start, 0, before)
                sprint(3)
                check_output(start, 3, before)
                check("data get block 11 208 8 Items[0].id", "minecraft:oak_log")
                sprint(1)
                check_output(start, 4, before + 4)
                load_log()
                sprint(9)
                check_output(start, 13, before + 4)
                command(process, "setblock 10 208 8 minecraft:air")
                sprint(7)
                check_output(start, 20, before + 4)
                check("data get block 11 208 8 Items[0].id", "minecraft:oak_log")
            print("PASS crafter consumed one log on tick four of each rising edge")

        def sensor():
            # Power an actual trapdoor four blocks from the sensor. Its opening
            # should register after travel, then clear. Wool blocks the return trip.
            command(process, "setblock 2 80 2 minecraft:sculk_sensor")
            command(process, "setblock 6 80 2 minecraft:iron_trapdoor")
            command(process, "setblock 7 80 2 minecraft:redstone_block")
            sprint(8)
            block(6, 2, "iron_trapdoor[open=true]")
            block(2, 2, "sculk_sensor[sculk_sensor_phase=active,power=8]")
            sprint(40)
            block(2, 2, "sculk_sensor[sculk_sensor_phase=inactive,power=0]")
            command(process, "setblock 4 80 2 minecraft:white_wool")
            command(process, "setblock 7 80 2 minecraft:air")
            sprint(8)
            block(6, 2, "iron_trapdoor[open=false]")
            block(2, 2, "sculk_sensor[sculk_sensor_phase=inactive,power=0]")
            print("PASS sculk sensor, cooldown and wool occlusion")

        def daylight():
            command(process, "weather clear")
            command(process, "time set noon")
            command(process, "setblock 12 80 12 minecraft:daylight_detector")
            sprint(40)
            block(12, 12, "daylight_detector[power=15]")
            # The command's success message follows light propagation and neighbour
            # updates. Measure console round trips, not the cost of a single tick.
            for trial in range(1, 4):
                for material in ("stone", "air"):
                    start = time.monotonic_ns()
                    check(f"fill 0 82 0 15 97 15 minecraft:{material}", "Successfully filled 4096 block(s)")
                    elapsed = (time.monotonic_ns() - start) / 1e6
                    print(f"FILL_RESULT trial={trial} blocks=4096 material={material} console_ms={elapsed:.2f}")
                    sprint(40)
                    if material == "stone":
                        block(12, 12, "daylight_detector")
                        check("execute unless block 12 80 12 minecraft:daylight_detector[power=15] run time query daytime",
                              "The time is ")
                    else:
                        block(12, 12, "daylight_detector[power=15]")
            command(process, "time set midnight")
            sprint(40)
            block(12, 12, "daylight_detector[power=0]")
            print("PASS daylight detector at noon and midnight")

        def powered_rails():
            # Use placements so the rail shape, neighbour updates and power are
            # all computed by the actual server, then tick all four carts together.
            tracks = ((2, 2, 1, 0), (13, 2, -1, 0), (2, 13, 0, -1), (13, 8, 0, 1))

            def cart_at(x, z):
                check(f"execute positioned {x}.5 90.0625 {z}.5 if entity "
                      "@e[type=minecraft:minecart,distance=..0.7] run time query daytime", "The time is ")

            for index, (x, z, dx, dz) in enumerate(tracks):
                command(process, f"setblock {x-dx} 90 {z-dz} minecraft:stone")
                for i in range(5):
                    u, v = x + dx * i, z + dz * i
                    command(process, f"setblock {u} 89 {v} minecraft:redstone_block")
                    command(process, f"setblock {u} 90 {v} minecraft:powered_rail")
                shape = "east_west" if dx else "north_south"
                check(f"execute if block {x} 90 {z} minecraft:powered_rail[shape={shape},powered=true] "
                      "run time query daytime", "The time is ")
                command(process, f'summon minecraft:minecart {x}.5 90.0625 {z}.5 {{Tags:["cart{index}"]}}')
                cart_at(x, z)
            sprint(10)
            for index, (x, z, dx, dz) in enumerate(tracks):
                cart_at(x + 2 * dx, z + 2 * dz)
                cart = f"@e[type=minecraft:minecart,tag=cart{index},limit=1]"
                axis, origin, sign = (0, x, dx) if dx else (2, z, dz)
                scaled = number(f"data get entity {cart} Pos[{axis}] 100000",
                                "after scale factor of 100000.00 is ")
                travel = sign * (scaled / 100000 - origin - 0.5)
                # Paper 26.4.1, a stationary cart starting against a stop.
                assert abs(travel - 2.09141442) < 0.00002, (index, travel)
                print(f"RAIL_RESULT ticks=10 dx={dx} dz={dz} travel={travel:.5f}")
            print("PASS powered rails launch four minecarts away from the end stops")

        def activator_rail():
            rider = "@e[type=minecraft:pig,tag=railpig,limit=1]"
            cart = "@e[type=minecraft:minecart,tag=railcart,limit=1]"
            command(process, "setblock 8 89 8 stone")
            command(process, "setblock 8 90 8 activator_rail")
            command(process, 'summon minecart 8.5 90.0625 8.5 {Tags:["railcart"]}')
            command(process, 'summon pig 8.5 90.0625 8.5 {NoAI:1b,Tags:["railpig"]}')
            check(f"ride {rider} mount {cart}", "started riding")
            sprint(2)
            check(f"execute as {rider} on vehicle if entity @s[tag=railcart] run time query daytime",
                  "The time is ")
            command(process, "setblock 8 89 8 redstone_block")
            check("execute if block 8 90 8 activator_rail[powered=true] run time query daytime",
                  "The time is ")
            sprint(3)
            check(f"ride {rider} dismount", "not riding any vehicle")
            check(f"execute if entity {cart} if entity {rider} run time query daytime", "The time is ")
            command(process, f"kill {rider}")
            command(process, f"kill {cart}")
            print("PASS powered activator rail dismounts a rider and ticks continue")

        def death_selectors():
            # Compare on the kill tick, before the death animation removes the mob.
            command(process, 'summon marker 7 100 7 {Tags:["kept_marker"]}')
            for kind in ("pig", "pillager"):
                command(process, f'summon {kind} 8 100 8 {{NoAI:1b,Tags:["dying"]}}')
                selectors = [f"@{letter}[type={kind},tag=dying]" for letter in ("e", "n")]
                for target in selectors:
                    check(f"execute if entity {target}", "Test passed. Count: 1")
                check(f"kill {selectors[0]}", "Killed")
                for target in selectors:
                    check(f"execute if entity {target}", "Test failed")
                check("execute if entity @e[tag=kept_marker]", "Test passed. Count: 1")
            command(process, "kill @e[tag=kept_marker]")
            sprint(21)
            print("PASS dying mobs leave @e and @n before removal while markers stay selectable")

        def floor_explosions():
            # A fresh iron golem survives all three hits without armour or a
            # player login grace period. Space the arenas beyond blast range.
            command(process, "difficulty normal")
            scenarios = (
                (112, "creeper", 3, "{ignited:1b,Fuse:1s}", 16750),
                (136, "end_crystal", 2, "{}", 65167),
                (160, "tnt", 2, "{fuse:1s}", 37742),
            )

            def health(tag):
                return number(f"data get entity @e[type=minecraft:iron_golem,tag={tag},limit=1] Health 1000",
                              "after scale factor of 1000.00 is ")

            failures = []
            for y, kind, distance, data, expected in scenarios:
                command(process, f"fill 3 {y-1} 6 13 {y-1} 10 minecraft:obsidian")
                command(process, f"fill 7 {y} 6 7 {y+2} 10 minecraft:obsidian")
                exposed, covered = f"east{y}", f"west{y}"
                for x, tag in ((8 + distance, exposed), (5, covered)):
                    command(process, f'summon minecraft:iron_golem {x}.5 {y} 8.5 {{NoAI:1b,Tags:["{tag}"]}}')
                    assert health(tag) == 100000, (kind, tag)
                command(process, f"summon minecraft:{kind} 8.5 {y} 8.5 {data}")
                if kind == "end_crystal":
                    command(process, "damage @e[type=minecraft:end_crystal,limit=1] 1")
                else:
                    sprint(1)
                hit, behind = 100000 - health(exposed), 100000 - health(covered)
                print(f"BLAST_RESULT source={kind} range={distance} damage={hit/1000:.3f} "
                      f"covered_range=3 covered_damage={behind/1000:.3f}")
                # 'data get' rounds the scaled remaining health down to an integer.
                if abs(hit - expected) > 1 or behind != 1000:
                    failures.append((kind, hit, expected, behind))
            assert not failures, failures
            print("PASS floor blasts on obsidian with and without a three-block wall")

        speeds = (("cow", 0.20), ("sheep", 0.23), ("pig", 0.25))

        def attribute(kind):
            return f"attribute @e[type=minecraft:{kind},tag=herd,limit=1] minecraft:movement_speed base"

        def verify_speed(kind, expected, stage):
            marker = "The base value of attribute "
            reply = check(f"{attribute(kind)} get", marker)
            match = re.search(marker + r".*? is ([\d.]+)", reply)
            assert match, (kind, reply)
            value = float(match[1])
            print(f"SPEED_RESULT animal={kind} stage={stage} base={value}")
            assert abs(value - expected) < 1e-7, (kind, stage, value, expected)

        def herd():
            command(process, "fill 2 185 7 13 185 9 minecraft:stone")
            for x, (kind, rate) in zip((3, 7, 11), speeds):
                command(process, f'summon minecraft:{kind} {x}.5 186 8.5 '
                        '{NoAI:1b,PersistenceRequired:1b,Tags:["herd"]}')
                verify_speed(kind, rate, "default")
            command(process, f"{attribute('cow')} set 0.375")
            verify_speed("cow", 0.375, "changed")

        def expect_playlist(cursor, active, stored):
            check("execute if block 12 150 13 minecraft:jukebox[has_record=true,playlist_mode=true] "
                  "run time query daytime", "The time is ")
            assert number("data get block 12 150 13 playlist_position 1",
                          "on block 12, 150, 13 after scale factor of 1.00 is ") == cursor
            check("data get block 12 150 13 RecordItem.id", f"minecraft:music_disc_{active}")
            check("data get block 12 151 13 Items[0].id", f"minecraft:music_disc_{stored}")
            assert number("data get block 12 150 13 RecordItem.count 1",
                          "on block 12, 150, 13 after scale factor of 1.00 is ") == 1
            assert number("data get block 12 151 13 Items[0].count 1",
                          "on block 12, 151, 13 after scale factor of 1.00 is ") == 1

            # A wildcard query must match exactly one item. The incoming
            # disc's slot receives the previous disc, even across a restart.
            assert number("data get block 12 151 13 Items[].Slot 1",
                          "on block 12, 151, 13 after scale factor of 1.00 is ") == 19
            return number("data get block 12 150 13 ticks_since_song_started 1",
                          "on block 12, 150, 13 after scale factor of 1.00 is ")

        def playlist():
            # Inspect server-side items and the saved cursor, with both listeners disabled.
            command(process, "setblock 12 150 13 minecraft:jukebox")
            command(process, "setblock 12 151 13 minecraft:chest")
            for slot, disc in ((2, "flurry"), (19, "cat")):
                command(process, f"item replace block 12 151 13 container.{slot} "
                                 f"with minecraft:music_disc_{disc} 1")
            sprint(2)
            assert expect_playlist(2, "flurry", "cat") <= 1
            sprint(1000)

        errors = []
        for scenario in (hopper, crafter, sensor, daylight, powered_rails, activator_rail,
                         death_selectors, floor_explosions, herd, playlist):
            try:
                scenario()
            except AssertionError as error:
                errors.append(f"{scenario.__name__}: {error}")
                print(f"FAIL {errors[-1]}")
    with running(server, folder, log) as process:
        command(process, f"gamerule {rule}")
        wait(process, log, "max_entity_cramming is currently set to 0")
        if not any(error.startswith("herd:") for error in errors):
            # Rely on the saved ticket. A second command or player join can mask
            # a missing activation during startup.
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                command(process, "execute if entity @e[tag=herd]")
                if b"Test passed. Count: 3" in log.read_bytes().splitlines():
                    break
                time.sleep(0.1)
            else:
                raise AssertionError("the saved herd did not return after restart")
            for kind, rate in speeds:
                verify_speed(kind, 0.375 if kind == "cow" else rate, "reloaded")
            print("PASS full pack animal speeds and a custom movement speed after restart")
        if not any(error.startswith("playlist:") for error in errors):
            check("tick freeze", "The game is frozen")
            # Restart is initially unfrozen. Account for ticks during startup
            # without letting a reset timer pass the test.
            elapsed = expect_playlist(2, "flurry", "cat")
            end = 154 * 20 + 20
            assert 1000 <= elapsed < end, elapsed
            sprint(end - elapsed)
            assert expect_playlist(2, "flurry", "cat") == end
            sprint(2)
            assert expect_playlist(19, "cat", "flurry") <= 1
            print("PASS full pack jukebox cursor, chest exchange and restart")
    print("PASS full pack starts at 24 and preserves a saved crowding limit of 0")
    if errors:
        raise AssertionError("\n".join(errors))


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sculith-content-") as tmp:
        verify(binary, Path(tmp))
        verify_gameplay(binary, Path(tmp) / "full-world")
