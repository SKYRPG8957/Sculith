"""Compare survival health and potion packets with the live full-pack world."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import struct
import tempfile
import time

from full_pack_encounters import NAME, Observer, PROTOCOL, VERSIONS, asset
from java_native import setup
from prepare_flat import command, running
from shared_resources import Fields, free_port


class Survivor(Observer):
    def __init__(self, port, process, log):
        self.health = None
        self.effects = []
        super().__init__(port, process, log)

    def receive(self):
        packet, fields = super().receive()
        if self.position is not None:
            if packet == self.cb["set_health"]:
                self.health = struct.unpack_from(">f", fields.data, fields.offset)[0]
            elif packet == self.cb["update_mob_effect"]:
                effect = Fields(fields.data[fields.offset:])
                effect.vi()  # One player and no other living actors in this fixture.
                self.effects.append((effect.vi(), effect.vi(), effect.vi()))
        return packet, fields

    def wait_for(self, condition, detail):
        deadline = time.monotonic() + 8
        while not condition():
            if time.monotonic() >= deadline:
                raise TimeoutError((detail, self.position, self.health, self.effects))
            self.pump(0.03)

    def hp(self):
        result = self.query(f"data get entity {NAME} Health 1000", r"after scale factor of 1000\.00 is (\d+)")
        hp = int(result[1]) / 1000
        self.wait_for(lambda: self.health is not None and abs(self.health - hp) < 0.0011, ("health", hp))
        return hp

    def recover(self, position):
        command(self.process, f"effect give {NAME} minecraft:instant_health 1 7 true")
        self.teleport("overworld", *position)
        self.wait_for(lambda: self.position == position, ("teleport", position))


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


def blasts(viewer, rounds):
    viewer.fill("overworld", (2, 195, 6), (13, 195, 10), "obsidian")
    command(viewer.process, f"attribute {NAME} minecraft:max_health base set 100")
    viewer.query("tick freeze", "The game is frozen")
    for trial in range(1, rounds + 1):
        for kind, distance, nbt, expected in (
            ("creeper", 3, "{ignited:1b,Fuse:1s}", 16.750),
            ("end_crystal", 2, "{}", 65.167),
            ("tnt", 2, "{fuse:1s}", 37.742),
        ):
            viewer.recover((8.5 + distance, 196.0, 8.5))
            viewer.sprint(24)
            assert viewer.hp() == 100
            command(viewer.process, f"summon minecraft:{kind} 8.5 196 8.5 {nbt}")
            if kind == "end_crystal":
                command(viewer.process, "damage @e[type=minecraft:end_crystal,limit=1] 1")
            viewer.sprint(1)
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
            falls(viewer, args.rounds)
            drinks(viewer)
            blasts(viewer, args.rounds)
        print("PASS full-pack player damage and potions")


if __name__ == "__main__":
    main()
