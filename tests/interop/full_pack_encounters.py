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
from shared_resources import Fields, ROOT, free_port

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
        self.respawns = 0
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
        if packet == self.cb["respawn"]:
            self.respawns += 1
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


def cross(viewer, source, target, pos):
    before = viewer.respawns
    viewer.teleport(source, *pos)
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        viewer.pump(0.1)
        if viewer.respawns > before:
            break
        viewer.send(viewer.sb["move_player_pos"], struct.pack(">dddB", *viewer.position, 1))
        viewer.send(viewer.sb["client_tick_end"])
    else:
        raise TimeoutError(("no portal transition", source, pos))
    viewer.pump(0.5)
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


def portals(viewer, indices, approach=0.0):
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
        a, b, c = map(math.floor, nether)
        viewer.ready("the_nether", a, b, c)
        front = c + (1 if approach else 3)
        viewer.fill("the_nether", (a - 1, b - 1, front), (a + 1, b - 1, c + 5), "obsidian")
        viewer.fill("the_nether", (a - 1, b, front), (a + 1, b + 2, c + 5), "air")
        viewer.teleport("the_nether", nether[0], nether[1], nether[2] + 4)
        viewer.sprint(330)
        contact = (nether[0], nether[1], nether[2] + approach)
        back = cross(viewer, "the_nether", "overworld", contact)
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


def structures(viewer):
    # Paper 26.4.1, seed 0. Read the decorated, running world rather than
    # the template palette. The two halves of the door start in another chunk.
    samples = {
        "desert_pyramid": (0, -3008, (
            (9, 58, -2999, "tnt"),
            (8, 73, -2996, "cut_sandstone"),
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


def run(server, case, distance, rounds, pairs):
    with tempfile.TemporaryDirectory(prefix="encounter-") as tmp:
        root = Path(tmp)
        log = root / "server.log"
        port = free_port()
        setup(root, port, {
            ("", "allow_nether"): json.dumps(case in ("natural", "portals", "shared", "edge")),
            ("", "allow_end"): json.dumps(case == "dragon"),
            ("networking.java", "view_distance"): str(max(distance, 9) if case == "dragon" else distance),
            ("networking.java", "simulation_distance"): str(distance),
            ("world", "generator"): '"normal"' if case in ("natural", "dragon", "structures") else '"flat"',
            ("world", "spawn_mobs"): json.dumps(case == "natural"),
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as settings:
            settings.write("level-seed=0\ndifficulty=normal\nspawn-protection=0\ngenerate-structures=true\n")
        print(f"ENCOUNTER case={case} java={VERSIONS[PROTOCOL]} simulation={distance}", flush=True)
        with running(server, root, log) as process, closing(Observer(port, process, log)) as viewer:
            if case == "natural":
                natural(viewer, rounds)
            elif case == "structures":
                structures(viewer)
            elif case == "interactions":
                footsteps(viewer)
                cramming(viewer)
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
        print(f"PASS {case}", flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    defaults = {"natural": 6, "structures": 4, "interactions": 4, "portals": 4, "shared": 4, "edge": 4, "dragon": 9}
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
