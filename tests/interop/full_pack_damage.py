"""Compare survival health and potion packets with the live full-pack world."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import struct
import tempfile

from full_pack_encounters import NAME, Observer, PROTOCOL, VERSIONS, asset
from java_native import setup
from java_profiles import wire_id
from prepare_flat import command, running
from shared_resources import Fields, free_port, varint


GOLEM = wire_id(PROTOCOL, "entity_type", asset("entities.json")["iron_golem"]["id"])

# Health loss on the official Java 26.4.1 server and Paper 26.4.1 build 94.
MELEE = (
    ("diamond_sword", None, 7, 1),
    ("diamond_axe", None, 9, 0),
    ("iron_hoe", None, 1, 0),
    ('diamond_sword[minecraft:enchantments={"minecraft:sharpness":5}]', None, 10, 4),
    ("diamond_sword", "strength", 10, 1),
    ("diamond_sword", "weakness", 3, 1),
    ('diamond_sword[minecraft:enchantments={"minecraft:sharpness":5,"minecraft:sweeping_edge":3}]',
     None, 10, 9.25),
    ("diamond_axe", "strength", 12, 0),
    ("mace", None, 6, 0),
    ("netherite_sword", None, 8, 1),
    ("iron_sword", None, 6, 1),
    ("wooden_pickaxe", None, 2, 0),
)

BLASTS = (
    ("creeper", 3, "{ignited:1b,Fuse:1s}", 16.750),
    ("end_crystal", 2, "{}", 65.167),
    ("tnt", 2, "{fuse:1s}", 37.742),
)


class Survivor(Observer):
    def __init__(self, port, process, log):
        self.golems = []
        self.health = None
        self.health_steps = []
        self.effects = []
        super().__init__(port, process, log)

    def receive(self):
        packet, fields = super().receive()
        if self.position is not None:
            if packet == self.cb["add_entity"]:
                actor = Fields(fields.data[fields.offset:])
                entity = actor.vi()
                actor.take(16)
                if actor.vi() == GOLEM:
                    self.golems.append(entity)
            elif packet == self.cb["set_health"]:
                hp = struct.unpack_from(">f", fields.data, fields.offset)[0]
                if hp != self.health:
                    self.health_steps.append(hp)
                self.health = hp
            elif packet == self.cb["update_mob_effect"]:
                effect = Fields(fields.data[fields.offset:])
                effect.vi()  # One player and no other living actors in this fixture.
                self.effects.append((effect.vi(), effect.vi(), effect.vi()))
        return packet, fields

    def hp(self):
        result = self.query(f"data get entity {NAME} Health 1000", r"after scale factor of 1000\.00 is (\d+)")
        hp = int(result[1]) / 1000
        self.wait_for(lambda: self.health is not None and abs(self.health - hp) < 0.0011, ("health", hp))
        return hp

    def recover(self, position):
        command(self.process, f"effect give {NAME} minecraft:instant_health 1 7 true")
        self.teleport("overworld", *position)
        self.wait_for(lambda: self.position == position, ("teleport", position))


def regeneration(viewer, name, health_updates):
    """Compare server food values and the receiving client's health changes."""
    def read(key):
        result = viewer.query(f"data get entity {name} {key} 1000", r"after scale factor of 1000\.00 is (\d+)")
        return int(result[1]) / 1000

    def food():
        return read("foodLevel"), read("foodSaturationLevel"), read("foodExhaustionLevel")

    viewer.query(f"damage {name} 9 minecraft:generic", "Applied 9 damage")
    assert (read("Health"), food()) == (11, (20, 5, 0))
    viewer.query("gamerule minecraft:natural_health_regeneration true", "is now set to true")
    start = viewer.age()
    viewer.pump(4.5)
    viewer.wait_for(lambda: viewer.age() >= start + 100, "food recovery")
    viewer.query("gamerule minecraft:natural_health_regeneration false", "is now set to false")
    # A food update can also repeat the current health on either edition.
    observed = []
    for value in health_updates():
        hp = round(float(value), 3)
        if not observed or hp != observed[-1]:
            observed.append(hp)
    # Official Java 26.4.1, normal difficulty, fresh player with 5 saturation.
    expected = [11, 11.833, 12.5, 13, 13.5, 13.833, 14, 14.167, 14.333, 14.5]
    assert observed == expected, (name, observed, expected)
    state = (read("Health"), food())
    assert state == (14.5, (20, 0, 1)), (name, state)
    print(f"FOOD_RECOVERY player={name} health={observed} food=20 saturation=0 exhaustion=1")


def falls(viewer, rounds):
    viewer.fill("overworld", (5, 99, 6), (11, 99, 10), "obsidian")
    for trial in range(1, rounds + 1):
        for height in (4, 10, 22):
            viewer.recover((8.5, 100.0 + height, 8.5))
            viewer.pump(0.3)
            assert viewer.hp() == 20
            corrections = viewer.corrections
            x, y, z = viewer.position
            vy = 0
            while y > 100:
                vy = (vy - 0.08) * 0.98
                y = max(100, y + vy)
                move = viewer.frame(viewer.sb["move_player_pos"], struct.pack(">dddB", x, y, z, int(y == 100)))
                viewer.socket.sendall(move + viewer.frame(viewer.sb["client_tick_end"]))
                viewer.pump(0.05)
            viewer.wait_for(lambda: viewer.health < 20, ("landing", height))
            lost = 20 - viewer.hp()
            viewer.query(f"data get entity {NAME} Pos[1] 1", r"after scale factor of 1\.00 is 100\b")
            print(f"FALL_RESULT trial={trial} height={height} damage={lost} corrections={viewer.corrections - corrections}")
            assert lost == height - 3 and viewer.corrections == corrections
            viewer.pump(0.65)


def melee(viewer):
    viewer.fill("overworld", (5, 99, 6), (12, 99, 12), "obsidian")
    viewer.teleport("overworld", 8.5, 100, 8.5)
    viewer.wait_for(lambda: viewer.position == (8.5, 100.0, 8.5), "melee arena")
    viewer.send(viewer.sb["move_player_pos"], struct.pack(">dddB", 8.5, 100.0, 8.5, 1))
    viewer.send(viewer.sb["client_tick_end"])

    def spawn(tag, x):
        before = len(viewer.golems)
        data = f'{{Tags:["{tag}"],NoAI:1b,Silent:1b,PersistenceRequired:1b}}'
        viewer.query(f"summon minecraft:iron_golem {x} 100 10.5 {data}", "Summoned new")
        viewer.wait_for(lambda: len(viewer.golems) > before, tag)
        return viewer.golems[before]

    def health(tag):
        match = viewer.query(f"data get entity @e[tag={tag},limit=1] Health 100",
                             r"after scale factor of 100\.00 is (\d+)")
        return int(match[1]) / 100

    for index, (item, effect, damage, sweep) in enumerate(MELEE):
        command(viewer.process, f"effect clear {NAME}")
        if effect:
            viewer.query(f"effect give {NAME} minecraft:{effect} 100 0 true", "Applied effect")
        viewer.query(f"item replace entity {NAME} weapon.mainhand with minecraft:{item} 1", "Replaced")
        main, near = f"primary{index}", f"near{index}"
        target = spawn(main, 8.5)
        spawn(near, 10.2)
        assert health(main) == health(near) == 100
        # Fully charge even the mace. The client and server need not run at equal speed.
        ready = viewer.age() + 36
        viewer.pump(1.7)
        viewer.wait_for(lambda: viewer.age() >= ready, "weapon charge")
        viewer.send(viewer.sb["attack"], varint(target))
        viewer.send(viewer.sb["client_tick_end"])
        viewer.wait_for(lambda: health(main) < 100, item)
        actual = (100 - health(main), 100 - health(near))
        print(f"MELEE_RESULT item={item} effect={effect} primary={actual[0]} sweep={actual[1]}")
        assert actual == (damage, sweep), (item, effect, actual, (damage, sweep))
        for tag in (main, near):
            viewer.query(f"kill @e[tag={tag}]", "Killed")
    command(viewer.process, f"clear {NAME}")
    command(viewer.process, f"effect clear {NAME}")


def drinks(viewer):
    effects = asset("effect.json")
    for sequence, (item, effect, level, duration) in enumerate((
        ("long_poison", "poison", 0, 1800),
        ("long_regeneration", "regeneration", 0, 1800),
        ("strong_poison", "poison", 1, 432),
        ("long_swiftness", "speed", 0, 9600),
    ), 1):
        command(viewer.process, f"clear {NAME}")
        command(viewer.process, f"effect clear {NAME}")
        command(viewer.process, f"effect give {NAME} minecraft:instant_health 1 7 true")
        viewer.send(viewer.sb["set_carried_item"], struct.pack(">h", 0))
        potion = f'minecraft:potion[minecraft:potion_contents={{potion:"minecraft:{item}"}}]'
        viewer.query(f"give {NAME} {potion} 1", "Gave 1")
        viewer.pump(0.1)
        viewer.effects.clear()
        viewer.send(viewer.sb["use_item"], bytes([0, sequence]) + struct.pack(">ff", 0, -90))
        viewer.wait_for(lambda: viewer.effects, item)
        effect_id = effects[effect]["id"]
        assert viewer.effects[0] == (effect_id, level, duration), (item, viewer.effects)
        viewer.query(f"data get entity {NAME} active_effects", rf'minecraft:{effect}"')
        remaining = viewer.query(f"data get entity {NAME} active_effects[0].duration 1",
                                 r"after scale factor of 1\.00 is (\d+)")
        count = int(remaining[1])
        print(f"POTION_RESULT name={item} effect=minecraft:{effect} amplifier={level} ticks={duration} remaining={count}")
        assert 0 < count <= duration, (item, count)
    command(viewer.process, f"effect clear {NAME}")


def detonate(viewer, kind, nbt):
    command(viewer.process, f"summon minecraft:{kind} 8.5 196 8.5 {nbt}")
    if kind == "end_crystal":
        command(viewer.process, "damage @e[type=minecraft:end_crystal,limit=1] 1")
    viewer.sprint(1)


def base_health(viewer, rounds):
    # Keep the default maximum here. Larger explosions are measured separately
    # with extra health so that death cannot truncate the damage.
    viewer.fill("overworld", (2, 195, 6), (13, 195, 10), "obsidian")
    viewer.query("tick freeze", "The game is frozen")
    for trial in range(1, rounds + 1):
        # Reference measurements at these exact coordinates on Paper 26.4.1 build 94.
        for distance, expected in ((2.875, 17.635), (3.0, 16.750), (3.125, 15.885)):
            for floor in ("obsidian", "stone", "air"):
                command(viewer.process, "kill @e[type=minecraft:item]")
                command(viewer.process, "fill 6 196 6 9 199 10 air")
                command(viewer.process, "fill 6 195 6 13 195 10 obsidian")
                command(viewer.process, f"setblock 8 195 8 {floor}")
                target = (8.5 + distance, 196.0, 8.5)
                viewer.recover(target)
                viewer.sprint(24)
                assert viewer.hp() == 20
                for axis, value in enumerate(target):
                    pos = viewer.query(f"data get entity {NAME} Pos[{axis}] 1000",
                                       r"after scale factor of 1000\.00 is (-?\d+)")
                    assert int(pos[1]) == round(1000 * value), (target, axis, pos)
                viewer.query(f"execute if block 8 195 8 {floor}", "Test passed")
                detonate(viewer, "creeper", "{ignited:1b,Fuse:1s}")
                viewer.sprint(1)
                lost = round(20 - viewer.hp(), 3)
                print(f"CREEPER_RESULT trial={trial} floor={floor} distance={distance} damage={lost}")
                assert lost == expected, (distance, floor, lost, expected)


def blasts(viewer, rounds):
    base_health(viewer, rounds)
    viewer.fill("overworld", (2, 195, 6), (13, 195, 10), "obsidian")
    command(viewer.process, f"attribute {NAME} minecraft:max_health base set 100")
    for trial in range(1, rounds + 1):
        for kind, distance, nbt, expected in BLASTS:
            viewer.recover((8.5 + distance, 196.0, 8.5))
            viewer.sprint(24)
            assert viewer.hp() == 100
            detonate(viewer, kind, nbt)
            lost = round(100 - viewer.hp(), 3)
            print(f"BLAST_RESULT trial={trial} source={kind} distance={distance} damage={lost}")
            assert lost == expected, (kind, lost, expected)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("--rounds", type=int, default=3)
    args = cli.parse_args()
    if args.rounds < 1:
        cli.error("rounds must be positive")
    with tempfile.TemporaryDirectory(prefix="damage-") as tmp:
        root = Path(tmp)
        log = root / "server.log"
        port = free_port()
        setup(root, port, {("logging", "color"): "false"})
        with (root / "server.properties").open("a", encoding="utf-8") as settings:
            settings.write("level-seed=0\ndifficulty=normal\nspawn-protection=0\n")
        print(f"PLAYER_DAMAGE java={VERSIONS[PROTOCOL]} rounds={args.rounds}")
        with running(args.server, root, log) as process, closing(Survivor(port, process, log)) as viewer:
            command(process, f"gamemode survival {NAME}")
            command(process, "gamerule minecraft:natural_health_regeneration false")
            viewer.teleport("overworld", 8.5, 100, 8.5)
            viewer.ready("overworld", 8, 100, 8)
            viewer.fill("overworld", (5, 99, 6), (11, 99, 10), "obsidian")
            viewer.health_steps.clear()
            regeneration(viewer, NAME, lambda: viewer.health_steps)
            falls(viewer, args.rounds)
            melee(viewer)
            drinks(viewer)
            blasts(viewer, args.rounds)
        print("PASS full-pack player damage and potions")


if __name__ == "__main__":
    main()
