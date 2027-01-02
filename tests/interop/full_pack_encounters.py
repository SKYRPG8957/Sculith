"""Run survival encounters on fresh full-pack worlds with a Java protocol client."""
import argparse
from collections import Counter
from contextlib import closing
import json
import math
from pathlib import Path
import re
import struct
import tempfile
import time

from java_native import setup
from java_profiles import VERSIONS, wire_id
from mixed_viewers import JavaViewer
from prepare_flat import command, running
from shared_resources import Fields, ROOT, free_port, varint

PROTOCOL = max(VERSIONS)
NAME = "EncounterTest"
SITES = (
    ("monument", "overworld", -1088, 64, -232, ("guardian",)),
    ("pillager_outpost", "overworld", 624, 80, 1656, ("pillager",)),
    ("fortress", "the_nether", -1472, 64, 24, ("blaze", "wither_skeleton")),
)


def asset(name):
    return json.loads((ROOT / "assets" / name).read_text(encoding="utf-8"))


PHASE = asset("tracked_data.json")["ender_dragon"]["DATA_PHASE"]
TYPES = asset("meta_data_type.json")
OBSERVED = {
    wire_id(PROTOCOL, "entity_type", entry["id"]): name
    for name, entry in asset("entities.json").items()
    if name in ("ender_dragon", "dragon_fireball", "area_effect_cloud", "end_crystal")
}


class Observer(JavaViewer):
    def __init__(self, port, process, log):
        self.process, self.log = process, log
        self.clock_update = None
        self.respawns = 0
        self.corrections_at_respawn = 0
        self.dragon = None
        self.phase = None
        self.phases = Counter()
        self.actors = {}
        self.breaths = 0
        super().__init__(port, NAME, None, 0, PROTOCOL)

    def close(self):
        self.socket.close()

    def receive(self):
        packet, fields = super().receive()
        if self.position is None:
            return packet, fields
        if packet == self.cb["set_time"]:
            update = fields.data[fields.offset + 8:]
            if update and update[0]:
                self.clock_update = update
        elif packet == self.cb["respawn"]:
            self.respawns += 1
            self.corrections_at_respawn = self.corrections
            self.send(self.sb["player_loaded"])
        elif packet == self.cb["set_health"]:
            assert struct.unpack(">f", fields.data[fields.offset:fields.offset + 4])[0] > 0, "player died"
        elif packet == self.cb["add_entity"]:
            # The viewer still consumes the original fields to acknowledge other play packets.
            copy = Fields(fields.data[fields.offset:])
            entity = copy.vi()
            copy.take(16)
            kind = OBSERVED.get(copy.vi())
            if kind == "ender_dragon":
                self.dragon = entity
            if kind and entity not in self.actors:
                self.actors[entity] = kind
                if kind == "area_effect_cloud" and self.phase == 5:
                    self.breaths += 1
        elif packet == self.cb["set_entity_data"] and self.dragon is not None:
            self.metadata(Fields(fields.data[fields.offset:]))
        return packet, fields

    def metadata(self, fields):
        if fields.vi() != self.dragon:
            return
        while (key := fields.take(1)[0]) != 255:
            kind = fields.vi()
            if key == PHASE["id"]:
                assert kind == PHASE["type_id"]
                self.phase = fields.vi()
                self.phases[self.phase] += 1
                return
            if kind in (TYPES["byte"], TYPES["boolean"]):
                fields.take(1)
            elif kind in (TYPES["int"], TYPES["pose"]):
                fields.vi()
            elif kind == TYPES["float"]:
                fields.take(4)
            else:
                # Unknown metadata can occur on an unrelated partial update.
                return

    def pump(self, seconds):
        deadline = time.monotonic() + seconds
        while (remaining := deadline - time.monotonic()) > 0:
            if self.readable(min(0.05, remaining)):
                self.event()

    def wait_for(self, condition, detail):
        deadline = time.monotonic() + 8
        while not condition():
            if time.monotonic() >= deadline:
                raise TimeoutError((detail, self.position))
            self.pump(0.03)

    def query(self, line, pattern, timeout=20):
        deadline = time.monotonic() + timeout
        with self.log.open("rb") as log:
            log.seek(0, 2)
            command(self.process, line)
            response = ""
            while time.monotonic() < deadline and self.process.poll() is None:
                self.pump(0.02)
                response += log.read().decode(errors="replace")
                match = re.search(pattern, response)
                if match:
                    return match
                if "[HERE]" in response or "Unknown or incomplete" in response:
                    break
        raise RuntimeError((line, pattern, response[-500:]))

    def freeze(self):
        self.query("tick freeze", "The game is frozen")
        command(self.process, f"gamemode survival {NAME}")
        for effect, level in (("resistance", 4), ("fire_resistance", 0), ("water_breathing", 0)):
            self.query(f"effect give {NAME} minecraft:{effect} infinite {level} true", "Applied effect")

    def age(self):
        return int(self.query("time query gametime", r"The game time is (\d+) ")[1])

    def sprint(self, count):
        self.query(f"tick sprint {count}t", f"Tick sprint completed after {count} ticks", 180)

    def teleport(self, dimension, x, y, z):
        self.query(f"execute in minecraft:{dimension} run tp {NAME} {x} {y} {z}", "Teleported", 90)

    def ready(self, dimension, x, y, z):
        # Fills can straddle an edge even when the player's own column is ready.
        deadline = time.monotonic() + 120
        for cx in range(x // 16 - 1, x // 16 + 2):
            for cz in range(z // 16 - 1, z // 16 + 2):
                while time.monotonic() < deadline:
                    line = f"execute in minecraft:{dimension} if loaded {cx * 16} {y} {cz * 16}"
                    result = self.query(line, "Test passed|Test failed")
                    if result[0] == "Test passed":
                        break
                    self.pump(0.1)
                else:
                    raise TimeoutError(("unloaded terrain", dimension, cx, cz))

    def fill(self, dimension, start, end, blocks):
        coords = " ".join(map(str, (*start, *end)))
        self.query(f"execute in minecraft:{dimension} run fill {coords} {blocks}",
                   "Successfully filled|No blocks were filled", 60)

    def count(self, dimension, pos, selector):
        x, y, z = pos
        line = f"execute in minecraft:{dimension} positioned {x} {y} {z} if entity {selector}"
        result = self.query(line, r"Test passed\. Count: (\d+)\b|Test failed")
        return int(result[1] or 0)


def natural(viewer, rounds):
    viewer.freeze()
    missing = set()
    for site, dimension, x, y, z, mobs in SITES:
        pos = (x + 0.5, y, z + 0.5)
        viewer.teleport(dimension, *pos)
        viewer.ready(dimension, x, y, z)
        viewer.fill(dimension, (x - 1, y - 1, z - 1), (x + 1, y + 2, z + 1), "obsidian")
        viewer.fill(dimension, (x, y, z), (x, y + 1, z), "air")
        for bottom, top in ((y - 16, y - 1), (y, y + 16)):
            viewer.fill(dimension, (x - 16, bottom, z - 16), (x + 16, top, z + 16),
                        "air replace minecraft:spawner")
        seen = Counter()
        for trial in range(1, rounds + 1):
            prefix = f"execute in minecraft:{dimension} run "
            command(viewer.process, prefix + "gamerule minecraft:spawn_mobs false")
            command(viewer.process, prefix + "kill @e[type=!minecraft:player]")
            viewer.sprint(30)  # Let dying actors unload before taking the baseline.
            command(viewer.process, prefix + "gamerule minecraft:spawn_mobs true")
            start = viewer.age()
            elapsed = 0
            for tick in (0, 200, 600, 1200):
                if tick:
                    viewer.sprint(tick - elapsed)
                elapsed = viewer.age() - start
                assert elapsed == tick, (site, trial, elapsed, tick)
                assert viewer.count(dimension, pos, f"@a[name={NAME},distance=..2]") == 1
                counts = {mob: viewer.count(dimension, pos, f"@e[type=minecraft:{mob},distance=..128]")
                          for mob in mobs}
                print("NATURAL_RESULT", json.dumps(dict(site=site, trial=trial, ticks=tick, **counts)), flush=True)
                if tick == 0:
                    assert not any(counts.values()), (site, "nonempty baseline", counts)
                seen.update(counts)
        # Population is stochastic. No single target count is a parity threshold.
        missing.update(mob for mob in mobs if not seen[mob])
    assert not missing, ("no natural spawns in any observation", sorted(missing))


def environment(viewer):
    # Java 26.4.1, with the clock stopped so adjacent queries see identical ticks.
    viewer.teleport("overworld", 0.5, 64, 0.5)
    viewer.ready("overworld", 0, 64, 0)
    viewer.freeze()
    viewer.query("gamerule minecraft:advance_time false", "advance_time is now set to false")
    viewer.query("time set 114000", "Set minecraft:overworld to 114000 tick")
    viewer.query("time set 114000", "already set to 114000 tick")
    viewer.query("time set midnight", "already at time marker minecraft:midnight")
    viewer.query("time query day", "Timeline minecraft:day is at 18000 tick")
    viewer.query("time query minecraft:moon", "Timeline minecraft:moon is at 114000 tick")
    for marker, ticks in (("night", 133000), ("minecraft:noon", 150000), ("day", 169000)):
        viewer.query(f"time set {marker}", "Set minecraft:overworld to time marker")
        viewer.query("time query time", f"Clock minecraft:overworld is at {ticks} tick")
    viewer.query("time set 198001", "Set minecraft:overworld to 198001 tick")
    for name, ticks in (("moon", 6001), ("villager_schedule", 6001), ("early_game", 198001)):
        viewer.query(f"time query {name}", f"Timeline minecraft:{name} is at {ticks} tick")
    viewer.query("time set 6000", "Set minecraft:overworld to 6000 tick")
    viewer.query("time query time", "Clock minecraft:overworld is at 6000 tick")
    # The score is consumed by commands and command blocks, independently of the translated text.
    viewer.query("scoreboard objectives add clock dummy", "Created new objective")
    store = "execute store result score saved clock store success score ok clock run "
    for line, result, success in (
        ("time set 114000", 114000, 1),
        ("time set midnight", 0, 0),
        ("time set night", 133000, 1),
        ("time query day", 13000, 1),
        ("time set 0", 0, 1),
        ("time pause", 1, 1),
        ("time pause", 0, 0),
        ("time rate 2", 1, 1),
        ("time rate 2", 0, 0),
        ("time rate 1", 1, 1),
        ("time resume", 1, 1),
        ("time resume", 0, 0),
        ("time set 2147483647", 2147483647, 1),
        ("time query time", 0, 1),
        ("time add 2", 2, 1),
    ):
        command(viewer.process, store + line)
        viewer.query("scoreboard players get saved clock", rf"saved has {result}\b")
        viewer.query("scoreboard players get ok clock", rf"ok has {success}\b")
    viewer.query("time set 54000", "Set minecraft:overworld to 54000 tick")
    viewer.query("time of the_end set 9600", "Set minecraft:the_end to 9600 tick")
    viewer.query("execute in the_end run time query time", "Clock minecraft:the_end is at 9600 tick")
    viewer.query("execute in the_end run time set night", "does not exist for clock minecraft:the_end")
    viewer.query("time of the_end query day", "not valid for clock minecraft:the_end")
    viewer.query("execute in the_nether run time set 101", "no default clock in dimension minecraft:the_nether")
    viewer.query("execute in the_nether run time of overworld query time", "Clock minecraft:overworld is at 54000 tick")
    viewer.query("time query time", "Clock minecraft:overworld is at 54000 tick")
    print("PASS CLOCK markers=3 timelines=4 scores=15 dimensions=3", flush=True)

    def paint(bounds, name, changed):
        reply = rf"\b{changed} biome entry/entries" if changed else "No biome entries were changed"
        viewer.query(f"fillbiome {bounds} minecraft:{name}", reply)

    paint("0 64 0 0 64 0", "swamp", 1)
    viewer.query("execute if biome 0 64 0 minecraft:swamp", "Test passed")
    viewer.query("execute if biome 3 67 3 minecraft:plains", "Test passed")
    paint("1 65 1 3 67 3", "swamp", 27)
    paint("3 67 3 4 68 4", "mangrove_swamp", 8)
    paint("-1 64 -1 0 67 0", "plains", 1)
    paint("-4 64 -4 -1 67 -1", "swamp", 64)
    paint("-4 64 -4 3 67 3", "desert replace minecraft:swamp", 90)
    viewer.query("execute if biome -1 65 -1 minecraft:desert", "Test passed")
    viewer.query("execute if biome 3 67 3 minecraft:mangrove_swamp", "Test passed")
    paint("0 64 0 7 71 7", "ice_caves", 512)
    paint("0 64 0 7 71 7", "ice_caves", 0)
    paint("0 64 0 7 71 7", "ice_caves replace minecraft:plains", 0)
    viewer.query("fillbiome -16 62 -16 16 93 15 plains", "maximum 32768, but specified 33792")
    viewer.query("gamerule minecraft:max_block_modifications 64", "max_block_modifications is now set to 64")
    viewer.query("fillbiome 0 64 0 4 67 3 swamp", "maximum 64, but specified 80")
    paint("3 67 3 0 64 0", "mangrove_swamp", 64)
    viewer.query("execute if biome 4 67 3 minecraft:ice_caves", "Test passed")
    print("PASS FILLBIOME negative=true replace=90 no_ops=2 limit=64", flush=True)

    # Single clock update, End registry index, positive VarLong, fractional tick and paused rate.
    viewer.teleport("the_end", 0.5, 80, 0.5)
    viewer.ready("the_end", 0, 80, 0)
    viewer.query("time of the_end add 500", "Set minecraft:the_end to 10100 tick")
    expected = varint(1) + varint(1) + varint(10100) + struct.pack(">ff", 0.0, 0.0)
    viewer.wait_for(lambda: viewer.clock_update == expected, ("End clock", viewer.clock_update))
    viewer.query("time query time", "Clock minecraft:overworld is at 54000 tick")
    print("PASS END_CLOCK id=1 time=10100 overworld=54000", flush=True)


def effects(viewer):
    dim = "overworld"
    command(viewer.process, f"gamemode creative {NAME}")
    viewer.teleport(dim, 8.5, 64, 0.5)
    viewer.ready(dim, 0, 64, 0)
    viewer.query("tick freeze", "The game is frozen")
    viewer.fill(dim, (-8, 63, -8), (8, 63, 8), "grass_block")
    who = "@e[type=minecraft:cow,limit=1]"

    def advance(ticks):
        finish = viewer.age() + ticks
        viewer.query(f"tick step {ticks}t", "Stepping")
        viewer.wait_for(lambda: viewer.age() >= finish, ("step", finish))
        assert viewer.age() == finish

    def field(key):
        reply = viewer.query(f"data get entity {who} {key}",
                             r"entity data: (.+)|Found no elements matching active_effects")
        return reply[1] or ""

    def verify(health, remaining, shield=0):
        assert float(field("Health").rstrip("f")) == health, (name, health)
        assert float(field("AbsorptionAmount").rstrip("f")) == shield, (name, shield)
        visible = field("active_effects")
        if remaining:
            assert re.search(rf"\bduration: {remaining}\b", visible), (name, remaining, visible)
            assert "show_icon: 0b" in visible and "show_particles: 0b" in visible, visible
        else:
            assert not visible, (name, visible)

    # Step a frozen world to observe NBT and actual incoming damage on both
    # sides of the boundary. No client wall-clock delay determines expiry.
    for name, amplifier, start, end in (
        ("resistance", 4, 10, 10), ("absorption", 1, 10, 10), ("health_boost", 1, 10, 10),
        ("regeneration", 2, 4, 5), ("poison", 1, 10, 9), ("wither", 2, 10, 8),
        ("instant_damage", 0, 10, 4), ("instant_health", 0, 4, 8),
        ("glowing", 0, 10, 10), ("strength", 3, 10, 10),
    ):
        command(viewer.process, "kill @e[type=!minecraft:player]")
        viewer.sprint(24)
        viewer.query("summon cow 1.5 64 1.5 {Health:" + str(start) + "f,NoAI:1b}", "Summoned")
        if name == "strength":
            viewer.query(f"effect give {who} minecraft:strength 4 0 true", "Applied effect")
        viewer.query(f"effect give {who} minecraft:{name} 1 {amplifier} true", "Applied effect")
        if name.startswith("instant_"):
            verify(start, 1)
            advance(1)
            verify(end, 0)
            advance(1)
            verify(end, 0)
            continue
        shield = 8 if name == "absorption" else 0
        verify(start, 20, shield)
        advance(19)
        verify(end, 1, shield)
        advance(1)
        verify(end, 60 if name == "strength" else 0)
        if name in ("resistance", "absorption"):
            viewer.query(f"damage {who} 4 minecraft:generic", "Applied 4 damage")
            end -= 4
        advance(1)
        verify(end, 59 if name == "strength" else 0)
    print("STATUS_EFFECTS cases=10 steps=38", flush=True)


def spawners(viewer):
    dim = "overworld"
    origin = (0.5, 64, 0.5)
    for setting in ("gamerule minecraft:spawn_mobs false", "gamerule minecraft:advance_time false",
                    "weather clear", "time set noon", f"gamemode creative {NAME}"):
        command(viewer.process, setting)
    viewer.teleport(dim, 8.5, 64, 0.5)
    viewer.ready(dim, 0, 64, 0)
    viewer.query("tick freeze", "The game is frozen")
    # Same open platform and 72-tick observation as on the Java 26.4.1 server.
    # A 400-tick minimum cooldown rules out a second successful spawn.
    cases = (
        ("control", "pig", None, 1),
        ("spectator", "pig", None, 0),
        ("no_sky", "pig", "sky_light_limit:0", 0),
        ("full_sky", "pig", "sky_light_limit:15", 1),
        ("dark", "pig", "block_light_limit:0", 1),
        ("requires_light", "pig", "block_light_limit:[11,15]", 0),
        ("normal_placement", "zombie", None, 0),
        ("custom_placement", "zombie", "sky_light_limit:{min_inclusive:15,max_inclusive:15}", 1),
        ("lit_floor", "pig", "block_light_limit:0", 0),
        ("lit_floor_allowed", "pig", "block_light_limit:[10,15]", 1),
        ("peaceful", "zombie", "", 0),
    )
    for source in ("block", "minecart"):
        command(viewer.process, "difficulty normal")
        viewer.fill(dim, (-8, 63, -8), (8, 63, 8), "grass_block")
        viewer.teleport(dim, 8.5, 64, 0.5)
        def place(mob, rule, *, traits="", choices="", radius=16, count=1, spectator=False):
            command(viewer.process, "setblock 0 64 0 air")
            command(viewer.process, "kill @e[type=!minecraft:player]")
            mode = "spectator" if spectator else "creative"
            command(viewer.process, f"gamemode {mode} {NAME}")
            viewer.sprint(28)
            selector = f"@e[type=minecraft:{mob},distance=..14]"
            assert viewer.count(dim, origin, selector) == 0
            custom = "" if rule is None else ",custom_spawn_rules:{" + rule + "}"
            data = ('{SpawnData:{entity:{id:"minecraft:' + mob + '"' + traits + '}' + custom
                    + '},Delay:0s,MinSpawnDelay:400s,MaxSpawnDelay:450s,MaxNearbyEntities:1s,'
                    + f'SpawnCount:{count}s,SpawnRange:3s,RequiredPlayerRange:{radius}s' + choices + '}')
            if source == "block":
                viewer.query("setblock 0 64 0 spawner" + data, "Changed the block")
                target = "block 0 64 0"
            else:
                viewer.query("summon minecraft:spawner_minecart 0.5 64.08 0.5 " + data, "Summoned new")
                target = "entity @e[type=minecraft:spawner_minecart,limit=1]"
            saved = inspect(target)
            assert f"minecraft:{mob}" in saved and ("custom_spawn_rules" in saved) == (rule is not None), (
                source, mob, rule, saved)
            return target, selector

        def inspect(target):
            return viewer.query(f"data get {target} SpawnData", r"has the following (?:block|entity) data: (.+)")[1]

        for label, mob, rule, expected in cases:
            if label == "lit_floor":
                viewer.fill(dim, (-8, 63, -8), (8, 63, 8), "sea_lantern")
            if label == "peaceful":
                command(viewer.process, "difficulty peaceful")
            target, selector = place(mob, rule, spectator=label == "spectator")
            viewer.sprint(72)
            actual = viewer.count(dim, origin, selector)
            assert actual == expected, (source, label, actual, expected, inspect(target))

        command(viewer.process, "difficulty normal")
        viewer.fill(dim, (-8, 63, -8), (8, 63, 8), "grass_block")
        target, pigs = place("pig", "", traits=",Pos:[-5.5d,64d,0.5d]")
        viewer.sprint(1)
        assert viewer.count(dim, (-5.5, 64, 0.5), "@e[type=minecraft:pig,distance=..0.05]") == 1, (
            source, "fixed position", inspect(target))
        target, pigs = place("pig", "", traits=",Pos:[-5.5d,63d,0.5d]")
        viewer.sprint(72)
        assert viewer.count(dim, origin, pigs) == 0, (source, "blocked position", inspect(target))
        for radius, count, expected in ((0, 1, 0), (-1, 1, 1), (16, 0, 0)):
            target, pigs = place("pig", "", radius=radius, count=count)
            viewer.sprint(72)
            assert viewer.count(dim, origin, pigs) == expected, (source, radius, count, inspect(target))

        # With SpawnRange 3 the search box ends at x=4. The first pig's
        # hitbox still intersects at 4.3, but is clear of the box at 4.6.
        for x, expected in ((4.3, 1), (4.6, 2)):
            target, pigs = place("pig", "", traits=",Pos:[-2.5d,64d,0.5d]")
            viewer.query(f"summon pig {x} 64 0.5", "Summoned new")
            viewer.sprint(1)
            assert viewer.count(dim, origin, pigs) == expected, (source, x, inspect(target))
        target, pigs = place("pig", "", count=24)
        viewer.sprint(72)
        assert viewer.count(dim, origin, pigs) == 1, (source, "wave cap", inspect(target))
        target, pigs = place("pig", "", traits=",Pos:[-5,64,0]")
        viewer.sprint(1)
        assert viewer.count(dim, (-5, 64, 0), "@e[type=minecraft:pig,distance=..0.05]") == 1, (
            source, "integer position", inspect(target))

        place("sheep", "", traits=",Age:-24000,Color:14b")
        viewer.sprint(72)
        viewer.query("data get entity @e[type=minecraft:sheep,limit=1] Color", r"entity data: 14b")
        table = (',SpawnPotentials:[{weight:1,data:{entity:{id:"minecraft:sheep",Color:9b},'
                 'custom_spawn_rules:{sky_light_limit:15}}}]')
        target, pigs = place("pig", "", choices=table)
        viewer.sprint(72)
        assert viewer.count(dim, origin, pigs) == 1
        after = inspect(target)
        assert "minecraft:sheep" in after and "9b" in after and "sky_light_limit" in after, (source, after)
        print(f"SPAWNER source={source} cases={len(cases) + 11}", flush=True)


def swamps(viewer, rounds):
    dim = "overworld"
    origin = (0.5, 64, 0.5)
    command(viewer.process, "gamerule minecraft:spawn_mobs false")
    command(viewer.process, "gamerule minecraft:advance_time false")
    command(viewer.process, "weather clear")
    viewer.teleport(dim, 0.5, 100, 0.5)
    for x in (-16, 0):
        for z in (-16, 0):
            viewer.ready(dim, x, 64, z)
    viewer.fill(dim, (-1, 99, -1), (1, 99, 1), "stone")
    viewer.teleport(dim, 0.5, 100, 0.5)
    viewer.freeze()
    viewer.fill(dim, (-32, 63, -32), (31, 63, 31), "stone")

    def count(kind):
        return viewer.count(dim, origin, f"@e[type=minecraft:{kind},distance=..49]")

    for biome in ("swamp", "mangrove_swamp", "plains"):
        viewer.query(f"fillbiome -32 60 -32 31 67 31 minecraft:{biome}", "biome entr")
        viewer.query(f"execute if biome 8 64 8 minecraft:{biome}", "Test passed")
        for moon, time_of_day in (("full", 18000), ("new", 114000)):
            viewer.query(f"time set {time_of_day}", f"to {time_of_day} tick")
            expect_slimes = biome != "plains" and moon == "full"
            seen = Counter()
            for trial in range(1, rounds + 1):
                # Large slimes can split twice. Wait for all generations to die.
                for _ in range(3):
                    command(viewer.process, "kill @e[type=!minecraft:player]")
                    viewer.sprint(32)
                assert count("slime") == 0, (biome, moon, "nonempty baseline")
                command(viewer.process, "gamerule minecraft:spawn_mobs true")
                viewer.sprint(380)
                command(viewer.process, "gamerule minecraft:spawn_mobs false")
                assert viewer.count(dim, (0.5, 100, 0.5), f"@a[name={NAME},distance=..2]") == 1
                counts = {kind: count(kind) for kind in ("slime", "zombie", "spider", "creeper")}
                print("SWAMP_RESULT", json.dumps(dict(biome=biome, moon=moon, trial=trial, **counts)), flush=True)
                seen.update(counts)
            # Nearby hostiles distinguish a correct negative from a disabled spawner.
            assert seen.total() > seen["slime"], (biome, moon, "no control spawns")
            assert bool(seen["slime"]) == expect_slimes, (biome, moon, seen)


def cross(viewer, source, target, pos):
    before = viewer.respawns
    viewer.teleport(source, *pos)
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        viewer.pump(0.1)
        if viewer.respawns > before:
            # A dimension change does not include the new position. Never send
            # the old coordinates back while waiting for the arrival teleport.
            if viewer.corrections > viewer.corrections_at_respawn:
                break
            continue
        viewer.send(viewer.sb["move_player_pos"], struct.pack(">dddB", *viewer.position, 1))
        viewer.send(viewer.sb["client_tick_end"])
    else:
        missing = "arrival teleport" if viewer.respawns > before else "dimension change"
        raise TimeoutError(("no portal " + missing, source, target, pos))
    viewer.query(f"data get entity {NAME} Dimension", f'"minecraft:{target}"')
    return viewer.position


def frame(viewer, dimension, x, y, z):
    viewer.teleport(dimension, x + 0.5, y, z + 2.5)
    viewer.ready(dimension, x, y, z)
    viewer.fill(dimension, (x - 2, y - 1, z - 2), (x + 3, y - 1, z + 3), "obsidian")
    viewer.fill(dimension, (x - 2, y, z - 2), (x + 3, y + 3, z + 3), "air")
    viewer.fill(dimension, (x - 1, y - 1, z), (x + 2, y + 3, z), "obsidian")
    viewer.fill(dimension, (x, y, z), (x + 1, y + 2, z), "nether_portal[axis=x]")


def shared_exits(viewer):
    viewer.freeze()
    viewer.query("tick unfreeze", "game is running normally")
    # Two entrances can quite legitimately lead to the same exit. Coming
    # back is a new nearest-portal search, not a promise to reverse the trip.
    for nx, nz, offset in ((12, 2, 80), (-20, -5, -80)):
        y = 100
        x, z = nx * 8 + 4, nz * 8 + 4
        frame(viewer, "the_nether", nx, y, nz)
        frame(viewer, "overworld", x, y, z)
        frame(viewer, "overworld", x + offset, y, z)
        viewer.sprint(330)
        origin = (x + offset + 0.5, y, z + 0.5)
        nether = cross(viewer, "overworld", "the_nether", origin)
        viewer.teleport("the_nether", nx + 0.5, y, nz + 2.5)
        viewer.sprint(330)
        back = cross(viewer, "the_nether", "overworld", nether)
        nearest = (x + 0.5, y, z + 0.5)
        print("SHARED_PORTAL_RESULT", json.dumps(dict(start=origin, nether=nether,
                                                      end=back, nearest=nearest)), flush=True)
        assert math.dist(nether, (nx + 0.5, y, nz + 0.5)) < 1.0
        assert math.dist(back, nearest) < 1.0


def portals(viewer, indices, approach=0.0, companion=None):
    viewer.freeze()
    viewer.query("tick unfreeze", "game is running normally")
    offsets = []
    for index in indices:
        # Each pair is 40 Nether blocks from the preceding one, outside the
        # search radius. The two crossings use survival's normal portal wait.
        x, y, z = 24 + 320 * index, 100, 8
        frame(viewer, "overworld", x, y, z)
        viewer.sprint(330)
        origin = (x + 0.5, y, z + 0.5)
        nether = cross(viewer, "overworld", "the_nether", origin)
        if companion:
            companion.cross("overworld", "the_nether", origin, nether)
        a, b, c = map(math.floor, nether)
        viewer.ready("the_nether", a, b, c)
        front = c + (1 if approach else 3)
        viewer.fill("the_nether", (a - 1, b - 1, front), (a + 1, b - 1, c + 5), "obsidian")
        viewer.fill("the_nether", (a - 1, b, front), (a + 1, b + 2, c + 5), "air")
        away = (nether[0], nether[1], nether[2] + 4)
        viewer.teleport("the_nether", *away)
        if companion:
            companion.position("the_nether", away)
        viewer.sprint(330)
        contact = (nether[0], nether[1], nether[2] + approach)
        back = cross(viewer, "the_nether", "overworld", contact)
        if companion:
            companion.cross("the_nether", "overworld", contact, back)
            # The portal cooldown only runs down outside the frame.
            companion.position("overworld", (x + 0.5, y, z + 2.5))
        offset = math.dist(origin, back)
        offsets.append(offset)
        print("PORTAL_RESULT", json.dumps(dict(pair=index + 1, start=origin, nether=nether,
                                               contact=contact, end=back, offset=offset)), flush=True)
    assert max(offsets) < 1.0, ("portal returned outside entrance", offsets)


def dragon(viewer, join_observer=None):
    viewer.freeze()
    viewer.teleport("the_end", 6.5, 69, 0.5)
    viewer.ready("the_end", 6, 69, 0)
    viewer.fill("the_end", (5, 68, -1), (7, 68, 1), "obsidian")
    viewer.teleport("the_end", 6.5, 69, 0.5)
    if join_observer is not None:
        join_observer()
    start = viewer.age()
    elapsed = 0
    for count in [100] + [400] * 50:
        viewer.sprint(count)
        elapsed += count
        measured = viewer.age() - start
        assert measured == elapsed, (measured, elapsed)
        viewer.pump(0.25)
        assert viewer.count("the_end", (0, 69, 0), f"@a[name={NAME},distance=..128]") == 1
        actors = Counter(viewer.actors.values())
        live = None
        if viewer.dragon is not None:
            assert actors["ender_dragon"] == 1, ("duplicate dragon", actors)
            command_line = ("execute in minecraft:the_end run data get entity "
                            "@e[type=minecraft:ender_dragon,limit=1] DragonPhase 1")
            live = int(viewer.query(command_line, r"after scale factor of 1\.00 is (-?\d+)")[1])
            assert 0 <= live <= 10 and live != 9, ("invalid phase on a healthy dragon", live)
        record = dict(ticks=elapsed, phases=viewer.phases, actors=actors,
                      live_phase=live, breath_clouds=viewer.breaths)
        print("DRAGON_RESULT", json.dumps(record), flush=True)
        # Require a visible landing, breath cloud while perched, takeoff and fireball.
        if (elapsed >= 6100 and viewer.phases[3] and viewer.phases[4]
                and viewer.breaths and actors["dragon_fireball"] and actors["end_crystal"] == 10):
            return
    raise AssertionError(("incomplete End encounter", record))


def perched_dragon(viewer):
    query = ("execute in minecraft:the_end run data get entity "
             "@e[type=minecraft:ender_dragon,limit=1]")
    raw = viewer.query(query, r"following entity data: (\{.*\})")[1]

    def field(name, pattern):
        match = re.search(r'(?:^|[ {,])"?' + re.escape(name) + r'"?: (' + pattern + ')', raw)
        assert match, (name, raw)
        return match[1]

    phase = int(field("DragonPhase", r"-?\d+"))
    if phase != 5:
        return {"phase": phase}
    ticks = int(field("sculith:perch_ticks", r"\d+"))
    if ticks < 10:
        return {"phase": phase, "ticks": ticks}
    return dict(phase=phase, ticks=ticks,
                breaths=int(field("sculith:flame_count", r"\d+")),
                dragon=field("UUID", r"\[I;[^]]+\]"),
                cloud=field("sculith:breath_cloud", r"\[I;[^]]+\]"))


def cloud_count(viewer):
    return viewer.count("the_end", (0, 69, 0), "@e[type=minecraft:area_effect_cloud,distance=..19]")


def single_breath(viewer):
    assert viewer.count("the_end", (0, 69, 0), "@e[type=minecraft:ender_dragon,distance=..160]") == 1
    state = perched_dragon(viewer)
    assert state["phase"] == 5 and cloud_count(viewer) == 1, state
    query = ("execute in minecraft:the_end positioned 0 69 0 run data get entity "
             "@e[type=minecraft:area_effect_cloud,distance=..19,limit=1]")
    raw = viewer.query(query, r"following entity data: (\{.*\})")[1]
    assert re.search(r'\bUUID"?: ' + re.escape(state["cloud"]), raw), (state, raw)
    assert re.search(r'\bOwner"?: ' + re.escape(state["dragon"]), raw), (state, raw)
    return state


def save_breath(viewer):
    viewer.freeze()
    viewer.teleport("the_end", 6.5, 69, 0.5)
    viewer.ready("the_end", 6, 69, 0)
    viewer.fill("the_end", (5, 68, -1), (7, 68, 1), "obsidian")
    viewer.teleport("the_end", 6.5, 69, 0.5)
    for _ in range(200):
        viewer.sprint(100)
        if cloud_count(viewer) != 1:
            continue
        # A fireball also creates a cloud. Wait for the dragon's perched attack.
        state = perched_dragon(viewer)
        if state["phase"] == 5 and 10 <= state["ticks"] <= 165:
            state = single_breath(viewer)
            viewer.query("save-all", "Saved the game", 60)
            print("BREATH_SAVED", json.dumps(state), flush=True)
            return state
    raise AssertionError("no active perched breath within 20000 ticks")


def resume_breath(viewer, saved):
    viewer.teleport("the_end", 6.5, 69, 0.5)
    viewer.ready("the_end", 6, 69, 0)
    # Terrain may be ready before its saved actors have been published.
    viewer.wait_for(lambda: viewer.count("the_end", (0, 69, 0),
                                         "@e[type=minecraft:ender_dragon,distance=..160]") >= 1
                    and cloud_count(viewer) >= 1, "restored dragon and its cloud")
    restored = single_breath(viewer)
    # A reset timer would create a duplicate cloud on the tenth tick.
    viewer.sprint(16)
    advanced = single_breath(viewer)
    for key in ("dragon", "cloud", "breaths"):
        assert saved[key] == restored[key] == advanced[key], (saved, restored, advanced)
    assert 0 <= restored["ticks"] - saved["ticks"] <= 2, (saved, restored)
    assert advanced["ticks"] == restored["ticks"] + 16, (restored, advanced)
    viewer.sprint(200 - advanced["ticks"])
    phase = perched_dragon(viewer)["phase"]
    assert phase == (4 if advanced["breaths"] == 4 else 6) and cloud_count(viewer) == 0, (phase, advanced)
    print("BREATH_RESTORED", json.dumps(restored), "next_phase", phase, flush=True)


def trap_data(viewer, pos):
    return viewer.query(f"data get block {pos}", r"has the following block data: (\{.*\})")[1]


def trap_ammo(viewer, pos):
    data = trap_data(viewer, pos)
    counts = tuple(map(int, re.findall(r"count: (\d+)", data)))
    assert "LootTable" not in data and data.count("minecraft:arrow") == len(counts), data
    slots = tuple(map(int, re.findall(r"Slot: (\d+)", data)))
    assert len(slots) == len(set(slots)) == len(counts) and all(slot < 9 for slot in slots), data
    return dict(zip(slots, counts, strict=True))


def jungle_traps(viewer):
    # Paper 26.4.1, seed 0. Both traps share a structure chunk. Reading their
    # saved data must not roll the loot or consume the neighbouring dispenser.
    traps = (("131 68 1117", "north", -9005282505029675408, 5),
             ("137 68 1115", "west", -3153581032646948788, 8))
    remaining = {}

    def arrows():
        return viewer.count("overworld", (134, 68, 1115), "@e[type=minecraft:arrow,distance=..16]")

    viewer.teleport("overworld", 134.5, 85, 1115.5)
    viewer.ready("overworld", 134, 68, 1115)
    viewer.query("tick freeze", "The game is frozen")
    assert arrows() == 0
    for index, (pos, direction, seed, after_shot) in enumerate(traps, 1):
        line = f"execute if block {pos} minecraft:dispenser[facing={direction},triggered=false]"
        assert viewer.query(line, "Test passed|Test failed")[0] == "Test passed", line
        before = trap_data(viewer, pos)
        assert "minecraft:chests/jungle_temple_dispenser" in before and str(seed) in before, before
        x, y, z = map(int, pos.split())
        power = (x, y + 1, z)
        viewer.fill("overworld", power, power, "redstone_block")
        viewer.sprint(10)
        remaining[pos] = trap_ammo(viewer, pos)
        assert sum(remaining[pos].values()) == after_shot and arrows() == index, (pos, remaining)
        viewer.fill("overworld", power, power, "air")
        viewer.sprint(5)
        assert trap_ammo(viewer, pos) == remaining[pos] and arrows() == index, (pos, remaining)
        print(f"TRAP_RESULT pos={pos} facing={direction} arrows={index} remaining={sum(remaining[pos].values())}", flush=True)
    viewer.query("tick unfreeze", "game is running normally")
    return remaining


def structures(viewer):
    # Paper 26.4.1, seed 0. Read the decorated, running world rather than
    # the template palette. The two halves of the door start in another chunk.
    samples = {
        "desert_pyramid": (0, -3008, (
            (9, 58, -2999, "tnt"),
            (8, 73, -2996, "cut_sandstone"),
            (15, 71, -3003, "suspicious_sand[dusted=0]"),
            (16, 68, -2999, "suspicious_sand[dusted=0]"),
            (16, 69, -3004, "sand"),
        )),
        "jungle_pyramid": (128, 1104, (
            (133, 79, 1110, "cobblestone_stairs[facing=south,shape=straight]"),
            (130, 67, 1110, "tripwire[attached=true,east=true,west=true]"),
            (137, 67, 1113, "redstone_wire[north=side,south=up,east=none,west=none]"),
            (138, 69, 1109, "redstone_wire[north=side,south=side,east=side,west=side]"),
        )),
        "swamp_hut": (-1824, 304, (
            (-1818, 71, 306, "oak_fence[north=true,south=true,east=false,west=false]"),
            (-1817, 70, 305, "oak_fence[west=true,east=false]"),
        )),
        "shipwreck": (-608, -560, (
            (-619, 46, -545, "birch_stairs[shape=straight,half=top,facing=east,waterlogged=true]"),
            (-617, 45, -546, "birch_fence[west=false,east=true,north=false,south=true,waterlogged=true]"),
            (-603, 40, -544, "oak_door[half=lower,facing=north]"),
            (-603, 41, -544, "oak_door[half=upper,facing=north]"),
        )),
    }
    command(viewer.process, f"gamemode creative {NAME}")
    remaining = {}
    for name, (x, z, blocks) in samples.items():
        location = viewer.query(
            f"execute in minecraft:overworld positioned 0 70 0 run locate structure minecraft:{name}",
            rf"minecraft:{name} is at \[(-?\d+), ~, (-?\d+)\]", 90)
        assert (int(location[1]), int(location[2])) == (x, z), (name, location[0])
        viewer.teleport("overworld", x + 0.5, 140, z + 0.5)
        viewer.ready("overworld", x, 140, z)
        for bx, by, bz, state in blocks:
            line = f"execute in minecraft:overworld if block {bx} {by} {bz} minecraft:{state}"
            assert viewer.query(line, "Test passed|Test failed")[0] == "Test passed", (name, line)
        print(f"STRUCTURE_RESULT name={name} x={x} z={z} checks={len(blocks)}", flush=True)
        if name == "jungle_pyramid":
            remaining = jungle_traps(viewer)
    return remaining


def footsteps(viewer):
    command(viewer.process, f"gamemode survival {NAME}")
    viewer.teleport("overworld", 13.5, 160, 5.5)
    viewer.ready("overworld", 14, 160, 5)
    viewer.fill("overworld", (11, 159, 3), (19, 159, 13), "stone")
    sensor = "17 160 8"

    def frequency():
        return int(viewer.query(f"data get block {sensor}", r"last_vibration_frequency: (\d+)")[1])

    # Walk parallel to the chunk edge. Replace the receiver each time so
    # an earlier vibration or a cooldown cannot satisfy the next assertion.
    for surface, wall in (("stone", "air"), ("stone", "white_wool"),
                          ("white_wool", "air"), ("stone", "air")):
        viewer.fill("overworld", (16, 160, 4), (16, 162, 12), wall)
        viewer.fill("overworld", (13, 159, 4), (14, 159, 12), surface)
        viewer.teleport("overworld", 14.5, 160, 5.5)
        viewer.pump(0.25)
        viewer.query(f"setblock {sensor} minecraft:sculk_sensor", "Changed the block")
        viewer.pump(0.4)
        assert frequency() == 0
        corrections = viewer.corrections
        for step in range(1, 16):
            pos = struct.pack(">dddB", 14.5, 160, 5.5 + step * 0.2, 1)
            move = viewer.frame(viewer.sb["move_player_pos"], pos)
            viewer.socket.sendall(move + viewer.frame(viewer.sb["client_tick_end"]))
            viewer.pump(0.05)
        viewer.pump(0.2)
        viewer.query(f"data get entity {NAME} Pos[2] 10", r"after scale factor of 10\.00 is 85\b")
        observed = frequency()
        print(f"STEP_RESULT surface={surface} wall={wall} frequency={observed}", flush=True)
        assert viewer.corrections == corrections
        assert observed == int(surface == "stone" and wall == "air")
        viewer.query(f"setblock {sensor} minecraft:air", "Changed the block")


def impact_vibrations(viewer):
    # Paper 26.4.1, survival. A hit on a mob is audible but does not make
    # its attacker the source of a warning. Decorations credit the player.
    viewer.teleport("overworld", 14.5, 160, 5.5)
    viewer.fill("overworld", (10, 159, 3), (28, 159, 13), "stone")
    command(viewer.process, "gamerule minecraft:spawn_wardens true")
    viewer.query("tick freeze", "The game is frozen")
    warning = 0
    for kind, amount, twice, frequency, warns in (
        ("cow", 1, False, 7, False),
        ("cow", 40, False, 15, False),
        ("armor_stand", 1, False, 7, True),
        ("armor_stand", 1, True, 15, True),
        ("item_frame", 1, False, 11, True),
    ):
        selector = f"@e[type=minecraft:{kind},limit=1]"
        nbt = {"cow": "{NoAI:1b,NoGravity:1b,PersistenceRequired:1b}",
               "armor_stand": "{NoGravity:1b}",
               "item_frame": '{Facing:1b,block_pos:[I;14,160,8],Item:{id:"minecraft:stone",count:1}}'}[kind]
        command(viewer.process, f"summon minecraft:{kind} 14.5 160 8.5 {nbt}")
        assert viewer.count("overworld", (14.5, 160, 8.5), f"@e[type=minecraft:{kind},distance=..1.5]") == 1
        hit = f"damage {selector} {amount} minecraft:player_attack by {NAME}"
        if twice:
            viewer.query(hit, "Applied .* damage")
            viewer.sprint(1)
        command(viewer.process, "setblock 21 160 8 minecraft:sculk_shrieker[can_summon=true]")
        command(viewer.process, "setblock 17 160 8 minecraft:sculk_sensor")
        viewer.query(hit, "Applied .* damage")
        viewer.sprint(12)
        actual = int(viewer.query("data get block 17 160 8", r"last_vibration_frequency: (\d+)")[1])
        active = viewer.query("execute if block 21 160 8 minecraft:sculk_shrieker[shrieking=true]",
                              "Test passed|Test failed")[0] == "Test passed"
        level = int(viewer.query(f"data get entity {NAME} warden_spawn_tracker.warning_level 1",
                                 r"after scale factor of 1\.00 is (\d+)")[1])
        warning += int(warns)
        print(f"IMPACT_RESULT type={kind} frequency={actual} shrieking={active} warning={level}", flush=True)
        assert (actual, active, level) == (frequency, warns, warning)
        viewer.fill("overworld", (10, 160, 3), (28, 164, 13), "air")
        command(viewer.process, f"kill @e[type=minecraft:{kind}]")
        command(viewer.process, "kill @e[type=minecraft:item]")
        # Let dropped entities finish removal and the 200-tick warning cooldown expire.
        viewer.sprint(205 if warns else 25)
    viewer.query("tick unfreeze", "game is running normally")


def cooking(viewer):
    # One named stack and one plain control per appliance. Equal item IDs alone
    # do not make two stacks mergeable.
    viewer.teleport("overworld", 9.5, 179, 5.5)
    viewer.ready("overworld", 8, 179, 8)
    viewer.query("tick freeze", "The game is frozen")
    pairs = [
        ("furnace", "raw_iron", "iron_ingot", 1),
        ("blast_furnace", "raw_iron", "iron_ingot", 2),
        ("smoker", "beef", "cooked_beef", 2),
    ]
    blocked = {}
    for i, (block, feed, result, _) in enumerate(pairs):
        for named in (True, False):
            pos = f"{3 + 2 * i + int(not named)} 179 3"
            viewer.query(f"setblock {pos} minecraft:{block}", "Changed the block")
            suffix = "[minecraft:custom_name='Festival token']" if named else ""
            for slot, item, n in ((2, result + suffix, 1), (0, feed, 2), (1, "coal", 1)):
                viewer.query(f"item replace block {pos} container.{slot} with minecraft:{item} {n}",
                             "Replaced a slot")
            state = trap_data(viewer, pos)
            assert ("Festival token" in state) == named and "minecraft:coal" in state, (block, state)
            assert "minecraft:" + feed in state and "minecraft:" + result in state, (block, state)
            if named:
                blocked[block] = state
    viewer.sprint(221)
    for i, (block, _, result, cooked) in enumerate(pairs):
        named = trap_data(viewer, f"{3 + 2 * i} 179 3")
        plain = trap_data(viewer, f"{4 + 2 * i} 179 3")
        assert named == blocked[block], (block, "incompatible output", blocked[block], named)
        assert f'count: {1 + cooked}, id: "minecraft:{result}"' in plain, (block, plain)
        assert "RecipesUsed" in plain and "minecraft:coal" not in plain, (block, plain)
        print(f"COOKING_RESULT block={block} protected=true plain={1 + cooked}", flush=True)


def cramming(viewer):
    viewer.teleport("overworld", 9.5, 179, 5.5)
    viewer.ready("overworld", 8, 179, 8)
    viewer.fill("overworld", (0, 178, 0), (15, 178, 15), "stone")
    viewer.teleport("overworld", 9.5, 179, 5.5)
    viewer.query("tick freeze", "The game is frozen")
    rule = "minecraft:max_entity_cramming"
    viewer.query(f"gamerule {rule}", r"max_entity_cramming is currently set to 24\b")
    for i, (size, limit) in enumerate(((24, 24), (25, 24), (25, 0))):
        if limit == 0:
            viewer.query(f"gamerule {rule} 0", r"max_entity_cramming is now set to 0\b")
        x = 2 + i * 5
        viewer.fill("overworld", (x - 1, 179, 7), (x + 1, 181, 9), "stone")
        viewer.fill("overworld", (x, 179, 8), (x, 181, 8), "air")
        tag = f"pen{i}"
        selector = f"@e[type=minecraft:cow,tag={tag}]"
        for _ in range(size):
            command(viewer.process, f'summon minecraft:cow {x}.5 179 8.5 '
                    f'{{PersistenceRequired:1b,Tags:["{tag}"]}}')
        assert viewer.count("overworld", (x, 179, 8), selector) == size
        start = viewer.age()
        viewer.sprint(80)
        assert viewer.age() - start == 80
        remaining = viewer.count("overworld", (x, 179, 8), selector)
        print(f"CRAMMING_RESULT limit={limit} initial={size} alive={remaining}", flush=True)
        # Damage rolls are independent. Multiple cows may die on one tick.
        if 0 < limit < size:
            assert 0 < remaining <= limit
        else:
            assert remaining == size


def livestock(viewer, rounds):
    # The attribute alone does not include the goal's speed or movement input.
    # Measure the steady part of an eight-block approach before the animal stops.
    viewer.teleport("overworld", 4.5, 160, 8.5)
    viewer.ready("overworld", 7, 160, 8)
    viewer.fill("overworld", (1, 159, 4), (15, 159, 12), "stone")
    viewer.teleport("overworld", 4.5, 160, 8.5)
    viewer.freeze()

    def position(who):
        return tuple(int(viewer.query(f"data get entity {who} Pos[{axis}] 100000",
                                      r"after scale factor of 100000(?:\.0+)? is (-?\d+)")[1]) / 100000
                     for axis in (0, 2))

    assert position(NAME) == (4.5, 8.5)
    # Paper 26.4.1-93. Use actual world time: a frozen sprint can advance
    # one additional game tick on Paper. AI may begin a tick later by entity ID.
    failures = []
    for kind, food, expected in (("cow", "wheat", .13766), ("sheep", "wheat", .14099), ("pig", "carrot", .19824)):
        viewer.query(f"item replace entity {NAME} weapon.mainhand with minecraft:{food} 1", "Replaced")
        who = f"@e[type=minecraft:{kind},tag=walker,limit=1]"
        for run in range(rounds):
            command(viewer.process, f'summon minecraft:{kind} 12.5 160 8.5 {{Tags:["walker"],PersistenceRequired:1b}}')
            assert position(who) == (12.5, 8.5)
            viewer.sprint(12)
            first = position(who)
            start = viewer.age()
            viewer.sprint(8)
            last = position(who)
            elapsed = viewer.age() - start
            assert elapsed == 8
            speed = (first[0] - last[0]) / elapsed
            print(f"HERD_RESULT kind={kind} run={run + 1} ticks={elapsed} from={first} to={last} "
                  f"speed={speed:.6f} reference={expected:.5f}", flush=True)
            if (abs(speed - expected) > .0005 or max(abs(z - 8.5) for z in (first[1], last[1])) > .01
                    or not 4.5 < last[0] < first[0] < 12.5):
                failures.append((kind, run + 1, speed, first, last))
            command(viewer.process, f"kill {who}")
            viewer.sprint(24)
    assert not failures, failures


def run(server, case, distance, rounds, pairs):
    with tempfile.TemporaryDirectory(prefix="encounter-") as tmp:
        root = Path(tmp)
        log = root / "server.log"
        port = free_port()
        in_end = case in ("dragon", "breath")
        setup(root, port, {
            ("", "allow_nether"): json.dumps(case in ("natural", "portals", "shared", "edge", "environment")),
            ("", "allow_end"): json.dumps(in_end or case == "environment"),
            ("networking.java", "view_distance"): str(max(distance, 9) if in_end else distance),
            ("networking.java", "simulation_distance"): str(distance),
            ("world", "generator"): '"normal"' if in_end or case in ("natural", "structures") else '"flat"',
            ("world", "spawn_mobs"): json.dumps(case in ("natural", "swamps")),
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as settings:
            settings.write("level-seed=0\ndifficulty=normal\nspawn-protection=0\ngenerate-structures=true\n")
        print(f"ENCOUNTER case={case} java={VERSIONS[PROTOCOL]} simulation={distance}", flush=True)
        with running(server, root, log) as process, closing(Observer(port, process, log)) as viewer:
            if case == "natural":
                natural(viewer, rounds)
            elif case == "effects":
                effects(viewer)
            elif case == "spawners":
                spawners(viewer)
            elif case == "swamps":
                swamps(viewer, rounds)
            elif case == "environment":
                environment(viewer)
            elif case == "breath":
                saved = save_breath(viewer)
            elif case == "structures":
                remaining = structures(viewer)
            elif case == "livestock":
                livestock(viewer, rounds)
            elif case == "interactions":
                footsteps(viewer)
                impact_vibrations(viewer)
                cramming(viewer)
                cooking(viewer)
            elif case == "shared":
                shared_exits(viewer)
            elif case == "portals":
                portals(viewer, range(pairs))
            elif case == "edge":
                # At (4184,100,8), scaling a side contact back by eight can put
                # the only source portal just beyond the 128-block search.
                portals(viewer, [13], approach=0.73)
            else:
                dragon(viewer)
        if case == "breath":
            log = root / "restarted.log"
            with running(server, root, log) as process:
                command(process, "tick freeze")
                with closing(Observer(port, process, log)) as viewer:
                    resume_breath(viewer, saved)
        if case == "structures":
            log = root / "restarted.log"
            with running(server, root, log) as process, closing(Observer(port, process, log)) as viewer:
                viewer.teleport("overworld", 134.5, 85, 1115.5)
                viewer.ready("overworld", 134, 68, 1115)
                assert len(remaining) == 2
                for pos, expected in remaining.items():
                    assert trap_ammo(viewer, pos) == expected, (pos, expected)
                print("TRAP_RESTART matched=2", flush=True)
        print(f"PASS {case}", flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    defaults = {"natural": 6, "swamps": 5, "spawners": 5, "effects": 4, "environment": 4, "structures": 4, "interactions": 4, "portals": 4, "shared": 4, "edge": 4,
                "dragon": 9, "breath": 4, "livestock": 4}
    cli.add_argument("--case", choices=list(defaults))
    cli.add_argument("--simulation", type=int, choices=range(2, 17))
    cli.add_argument("--rounds", type=int, default=3)
    cli.add_argument("--pairs", type=int, default=16)
    args = cli.parse_args()
    if args.rounds < 1 or args.pairs < 1:
        cli.error("rounds and pairs must be positive")
    for case in ([args.case] if args.case else defaults):
        run(args.server, case, args.simulation or defaults[case], args.rounds, args.pairs)


if __name__ == "__main__":
    main()
