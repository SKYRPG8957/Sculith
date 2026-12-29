"""Compare Java shipwreck loot with Paper and follow the map onto Bedrock after restart."""
import argparse
from contextlib import closing
from hashlib import sha256
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time

from full_pack_encounters import NAME, PROTOCOL, Observer, asset, trap_data
from java_native import setup
from java_profiles import wire_id
from pick_events import WIRE_ITEMS
from prepare_flat import command, running, wait
from shared_resources import Fields, free_port, read_nbt, varint

# Paper 26.4.1-93, overworld seed 0. Hash of colors[] before any local exploration.
PREVIEW = "6a195d7d80012cbe2a09e02a50d6d8ee4f0985e6195808e95126ed180ef6a3bd"
TREASURE = {"type": "minecraft:red_x", "x": 9, "z": -343, "rotation": 180}
COMPONENTS = {wire_id(PROTOCOL, "data_component_type", value["id"]): name
              for name, value in asset("data_component.json").items()}
RED_X = next(i for i, marker in enumerate(asset("map_decorations.json")) if marker["name"] == "red_x")


def item(fields):
    count = fields.vi()
    if not count:
        return None
    name = WIRE_ITEMS[PROTOCOL][fields.vi()]
    added, removed = fields.vi(), fields.vi()
    assert added <= 8 and not removed
    patch = {}
    for _ in range(added):
        key = COMPONENTS[fields.vi()].removeprefix("minecraft:")
        assert key not in patch
        if key == "map_id":
            patch[key] = fields.vi()
        elif key in ("enchantments", "stored_enchantments", "suspicious_stew_effects"):
            length = fields.vi()
            assert 0 < length <= 128
            patch[key] = [(fields.vi(), fields.vi()) for _ in range(length)]
        elif key == "potion_contents":
            # The ancient city fixture uses a standard potion without overrides.
            assert fields.take(1) == b"\x01"
            patch[key] = fields.vi()
            assert fields.take(3) == b"\0\0\0"
        elif key == "map_decorations":
            patch[key] = read_nbt(fields)
        else:
            raise AssertionError((name, key))
    return name, count, patch


def supply_slots():
    # Paper 26.4.1-93. Protocol 779 uses enchantment 3 for Blast Protection
    # and effect 14 for Blindness. Each stew lasts five seconds.
    stacks = {index: ("coal", count, {}) for index, count in
              [(0, 3), (3, 2), (11, 1), (14, 6), (15, 1), (18, 1), (21, 1)]}
    stacks[2] = ("leather_boots", 1, {"enchantments": [(3, 1)]})
    for index in (9, 26):
        stacks[index] = ("suspicious_stew", 1, {"suspicious_stew_effects": [(14, 100)]})
    return stacks


def map_slots():
    stacks = {index: ("paper", 1, {}) for index in (5, 9, 19, 21)}
    stacks[0] = ("buried_treasure_map", 1, {"map_id": 0, "map_decorations": {"+": TREASURE}})
    for index in (4, 10, 12, 14):
        stacks[index] = ("feather", 2 if index == 12 else 1, {})
    return stacks


class Cartographer(Observer):
    window = contents = image = None

    def receive(self):
        packet, fields = super().receive()
        if self.position is None:
            return packet, fields
        data = Fields(fields.data[fields.offset:])
        if packet == self.cb["open_screen"]:
            self.window = data.vi()
            self.contents = None
        elif packet == self.cb["container_set_content"] and data.vi() == self.window:
            revision, size = data.vi(), data.vi()
            assert size == 63
            stacks = [item(data) for _ in range(size)]
            assert item(data) is None and not data.rest()
            self.contents = revision, stacks
        elif packet == self.cb["container_set_slot"] and self.contents and data.vi() == self.window:
            revision = data.vi()
            slot, = struct.unpack(">h", data.take(2))
            assert 0 <= slot < 63
            stacks = self.contents[1]
            stacks[slot] = item(data)
            assert not data.rest()
            self.contents = revision, stacks
        elif packet == self.cb["map_item_data"]:
            self.read_image(data)
        return packet, fields

    def read_image(self, data):
        map_id = data.vi()
        assert map_id == 0
        assert data.take(3) == b"\x01\x00\x01"  # scale, unlocked, icons present
        icons = []
        count = data.vi()
        assert 0 < count <= 256
        for _ in range(count):
            icons.append((data.vi(), *struct.unpack(">bbb", data.take(3))))
            if data.take(1)[0]:
                read_nbt(data)
        assert [icon for icon in icons if icon[0] == RED_X] == [(RED_X, -54, 105, 8)], icons
        width = data.take(1)[0]
        if width:
            assert width == 128 and data.take(3) == bytes([128, 0, 0])
            assert data.vi() == 16384
            self.image = sha256(data.take(16384)).hexdigest()
            assert self.image == PREVIEW, self.image
        assert not data.rest()

    def open_chest(self, x, y, z, name, sequence, expected):
        self.teleport("overworld", x + .5, y + 1, z + .5)
        self.ready("overworld", x, y, z)
        self.pump(.4)
        if name:
            self.query(f"data get block {x} {y} {z}", f"minecraft:chests/shipwreck_{name}")
        self.contents = self.window = None
        packed = (x << 38) | (z << 12) | y
        self.send(self.sb["use_item_on"], struct.pack(">BQBfffBBB", 0, packed, 1, .5, 1., .5, 0, 0, sequence))
        self.wait_for(lambda: self.contents, f"no chest inventory at {x} {y} {z}")
        revision, items = self.contents
        slots = {i: stack for i, stack in enumerate(items[:27]) if stack}
        assert slots == expected, (name, slots)
        return revision

    def close_chest(self):
        self.send(self.sb["container_close"], varint(self.window))
        self.window = self.contents = None
        self.pump(.2)

    def swap_map(self, revision):
        # The client omits predicted slot hashes so the server will return
        # both changed slots. Wait for these before closing the menu.
        chest, hand = self.contents[1][0], self.contents[1][54]
        self.send(self.sb["container_click"], varint(self.window) + varint(revision) + bytes([0, 0, 0, 2, 0, 0]))
        self.wait_for(lambda: self.contents[1][0] == hand and self.contents[1][54] == chest,
                      "missing shipwreck swap confirmation")

    def command_maps(self, *, insert):
        # The shipwreck already issued map 0. Rolling once into a non-container
        # must not consume ID 1 or claim a new destination. The next two maps
        # share an item type but must remain separate, including after reload.
        pos = "221 120 144"
        if insert:
            issue = f"execute positioned 224 62 145 run loot insert {pos} loot minecraft:chests/shipwreck_map"
            command(self.process, f"setblock {pos} minecraft:stone")
            command(self.process, issue)
            command(self.process, f"setblock {pos} minecraft:barrel")
            command(self.process, issue)
            command(self.process, issue)
        data = trap_data(self, pos)
        ids = sorted(map(int, re.findall(r'minecraft:map_id"?\s*:\s*(\d+)', data)))
        assert ids == [1, 2] and data.count("minecraft:buried_treasure_map") == 2, data
        print(f"PASS MAP_COMMAND restored={int(not insert)} ids=1,2", flush=True)

    def return_map(self):
        # Re-open the saved chest to inspect both inventories in one packet.
        slots = map_slots()
        treasure = slots.pop(0)
        revision = self.open_chest(224, 62, 145, None, 1, slots)
        inventory = self.contents[1][27:]
        assert inventory[27] == treasure and inventory.count(treasure) == 1, inventory
        self.swap_map(revision)
        self.close_chest()
        self.open_chest(224, 62, 145, None, 2, map_slots())
        assert treasure not in self.contents[1][27:]
        self.close_chest()
        self.teleport("overworld", 224.5, 90, 139.5)
        print("PASS MAP_JAVA_RESTORED chest=1 hotbar=0", flush=True)

    def check_transfer(self):
        slots = map_slots()
        treasure = slots.pop(0)
        self.open_chest(224, 62, 145, None, 1, slots)
        assert treasure not in self.contents[1][27:]
        self.close_chest()

    def open_shipwreck(self):
        # Approach from the west so the first generated slice is (13, 8).
        self.teleport("overworld", 219.5, 61, 142.5)
        self.ready("overworld", 219, 61, 142)
        self.teleport("overworld", 224.5, 90, 139.5)
        self.ready("overworld", 224, 62, 145)
        self.open_chest(235, 62, 144, "supply", 1, supply_slots())
        self.close_chest()
        revision = self.open_chest(224, 62, 145, "map", 2, map_slots())
        self.swap_map(revision)
        self.wait_for(lambda: self.image, "no map update after the hotbar swap")
        self.close_chest()
        print(f"PASS MAP_JAVA protocol={PROTOCOL} id=0 marker=-54,105 sha256={self.image}", flush=True)


def trade_fixture(viewer, name):
    # The map has already been obtained from a real wreck. Offer another copy
    # of the same ID to check the trade preview, payment and delivery in isolation.
    viewer.fill("overworld", (222, 119, 144), (226, 119, 149), "stone")
    viewer.fill("overworld", (222, 120, 144), (226, 123, 149), "air")
    command(viewer.process, f"gamemode survival {name}")
    command(viewer.process, f"clear {name}")
    command(viewer.process, f"tp {name} 224.5 120 145.5")
    command(viewer.process, f"give {name} emerald 30")
    command(viewer.process, f"give {name} compass 2")
    command(viewer.process, 'summon villager 224.5 120 147.5 {NoAI:1b,Xp:10,VillagerDataFinalized:1b,'
            'VillagerData:{type:"minecraft:plains",profession:"minecraft:cartographer",level:2},'
            'Offers:{Recipes:[{buy:{id:"minecraft:emerald",count:12},buyB:{id:"minecraft:compass",count:1},'
            'sell:{id:"minecraft:buried_treasure_map",count:1,components:{"minecraft:map_id":0}},'
            'uses:0,maxUses:2,demand:3,priceMultiplier:0.1f}]}}')


def bedrock(root, port, probe, protocol, viewer, mode):
    trade = mode == "--trade-map"
    label = "MAP_TRADE" if trade else "MAP_BEDROCK"
    transcript = root / f"map-{mode}.log"
    name = f"TradeBed{protocol}" if trade else f"MapBed{protocol}"
    with transcript.open("w") as out, subprocess.Popen(
        [probe.resolve(), f"http://127.0.0.1:{port}", mode], cwd=root,
        stdout=out, stderr=subprocess.STDOUT,
    ) as client:
        try:
            wait(client, transcript, f"{label}_READY protocol={protocol} player={name}", seconds=45)
            if trade:
                trade_fixture(viewer, name)
            elif mode == "--treasure-chest":
                command(viewer.process, f"tp {name} 224.5 63 145.5")
            deadline = time.monotonic() + 32
            while client.poll() is None and time.monotonic() < deadline:
                viewer.pump(.05)
            lines = transcript.read_text(errors="replace")
            assert client.poll() == 0 and f"PASS {label} protocol={protocol}" in lines, lines[-2000:]
            if trade:
                assert f"PASS MAP_TRADE protocol={protocol} purchases=2 paid=30+2 uuid=1 exhausted=true" in lines, lines[-2000:]
            else:
                assert f"MAP_BEDROCK_REQUEST protocol={protocol} uuid=1" in lines and PREVIEW in lines
                assert (f"MAP_BEDROCK_TAKEN protocol={protocol} uuid=1" in lines) == (mode == "--treasure-chest")
            print(lines.strip(), flush=True)
        finally:
            if client.poll() is None:
                client.terminate()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("probe", type=Path)
    cli.add_argument("protocol", type=int, choices=(2225, 2259))
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="explorer-map-") as directory:
        root = Path(directory)
        java, port = free_port(), free_port()
        while java == port:
            port = free_port()
        setup(root, java, {
            ("world", "generator"): '"normal"',
            ("networking.java", "view_distance"): "4",
            ("networking.java", "simulation_distance"): "4",
            ("networking.bedrock", "enabled"): "true",
            ("networking.bedrock", "online_mode"): "false",
            ("networking.bedrock.authentication", "enabled"): "false",
            ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{port}"',
            ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("networking.bedrock", "view_distance"): "4",
            ("networking.bedrock", "simulation_distance"): "4",
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as f:
            f.write("level-seed=0\nspawn-protection=0\ngenerate-structures=true\n")
        log = root / "server.log"
        with running(args.server, root, log) as process, closing(Cartographer(java, process, log)) as viewer:
            command(process, f"gamemode creative {NAME}")
            command(process, "clear @a")
            viewer.open_shipwreck()
            viewer.command_maps(insert=True)
        with running(args.server, root, log) as process, closing(Cartographer(java, process, log)) as viewer:
            viewer.wait_for(lambda: viewer.image, "map lost after restart")
            viewer.return_map()
            viewer.command_maps(insert=False)
            bedrock(root, port, args.probe, args.protocol, viewer, "--treasure-chest")
        with running(args.server, root, log) as process, closing(Cartographer(java, process, log)) as viewer:
            viewer.check_transfer()
            bedrock(root, port, args.probe, args.protocol, viewer, "--treasure-map")
            bedrock(root, port, args.probe, args.protocol, viewer, "--trade-map")
            print(f"PASS MAP_SHARED protocol={args.protocol} chest=0 java=0 bedrock=1 restarts=2", flush=True)


if __name__ == "__main__":
    main()
