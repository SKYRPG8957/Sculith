"""Open a real cartographer menu over Java, then verify persisted offers on restart."""
import argparse
from contextlib import closing
from pathlib import Path
import struct
import tempfile

from explorer_maps import item
from full_pack_encounters import NAME, PROTOCOL, Observer, asset
from java_native import setup
from java_profiles import wire_id
from pick_events import WIRE_ITEMS
from prepare_flat import command, running
from shared_resources import Fields, free_port, varint

VILLAGER = wire_id(PROTOCOL, "entity_type", asset("entities.json")["villager"]["id"])


def cost(fields):
    name = WIRE_ITEMS[PROTOCOL][fields.vi()]
    count = fields.vi()
    assert fields.vi() == 0  # No predicates on emeralds or compasses.
    return name, count


class Shopper(Observer):
    villager = offers = window = None

    def receive(self):
        packet, fields = super().receive()
        if self.position is None:
            return packet, fields
        if packet == self.cb["add_entity"]:
            data = Fields(fields.data[fields.offset:])
            actor = data.vi()
            data.take(16)
            if data.vi() == VILLAGER and struct.unpack(">ddd", data.take(24)) == (224.5, 120, 147.5):
                self.villager = actor
        elif packet == self.cb["merchant_offers"]:
            data = Fields(fields.data[fields.offset:])
            self.window = data.vi()
            size = data.vi()
            assert size == 2, size
            offers = []
            for _ in range(size):
                primary = cost(data)
                output = item(data)
                secondary = cost(data) if data.take(1)[0] else None
                stock = struct.unpack(">?iiiifi", data.take(25))
                assert not stock[0] and stock[1:3] == (0, 12)
                offers.append((primary, secondary, output, stock))
            assert (data.vi(), data.vi()) == (3, 70)
            assert data.take(2) == bytes((1, 1)) and not data.rest()
            self.offers = offers
        return packet, fields

    def open(self):
        self.wait_for(lambda: self.villager, "cartographer not sent")
        self.send(self.sb["interact"], varint(self.villager) + bytes((0, 0, 0)))
        self.wait_for(lambda: self.offers, "no trades")
        self.send(self.sb["container_close"], varint(self.window))
        self.pump(.1)
        return self.offers


def verify(offers):
    # Level 3 rolls two distinct options from three. At least one must be a map.
    assert len({output[0] for _, _, output, _ in offers}) == 2
    ids = set()
    for primary, secondary, (name, count, patch), _ in offers:
        assert count == 1
        if name == "emerald":
            assert primary == ("compass", 1) and secondary is None and not patch
            continue
        trial = name == "buried_trial_chambers_map"
        assert trial or name == "ocean_monument_map"
        assert primary == ("emerald", 12 if trial else 13) and secondary == ("compass", 1)
        assert 0 <= patch["map_id"] < 2 and patch["map_id"] not in ids
        ids.add(patch["map_id"])
        marker = patch["map_decorations"]["+"]
        assert marker["type"] == ("minecraft:trial_chambers" if trial else "minecraft:monument")
        assert marker["rotation"] == 180
        if trial:
            assert (marker["x"], marker["z"]) == (224, 80)
        print(f"TRADE_MAP {name} id={patch['map_id']} x={marker['x']} z={marker['z']}", flush=True)
    assert ids == set(range(len(ids))) and ids


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cartographer-") as directory:
        root = Path(directory)
        port = free_port()
        setup(root, port, {
            ("world", "generator"): '"normal"',
            ("networking.java", "view_distance"): "4",
            ("networking.java", "simulation_distance"): "4",
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as f:
            f.write("level-seed=0\nspawn-protection=0\ngenerate-structures=true\n")
        original = None
        for boot in range(2):
            log = root / f"server-{boot}.log"
            with running(args.server, root, log) as process, closing(Shopper(port, process, log)) as viewer:
                command(process, f"gamemode creative {NAME}")
                viewer.teleport("overworld", 224.5, 120, 145.5)
                viewer.ready("overworld", 224, 120, 145)
                if not boot:
                    viewer.fill("overworld", (222, 119, 144), (226, 119, 149), "stone")
                    viewer.fill("overworld", (222, 120, 144), (226, 123, 149), "air")
                    command(process, 'summon villager 224.5 120 147.5 {NoAI:1b,PersistenceRequired:1b,Xp:70,'
                            'VillagerDataFinalized:1b,VillagerData:{type:"minecraft:plains",'
                            'profession:"minecraft:cartographer",level:3}}')
                offers = viewer.open()
                if not boot:
                    original = offers
                else:
                    assert offers == original, (original, offers)
                    verify(offers)
        print(f"PASS CARTOGRAPHER Java={PROTOCOL} two generated offers survived restart")


if __name__ == "__main__":
    main()
