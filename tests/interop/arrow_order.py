"""Check ordered arrow removals and surviving IDs across command batches."""
import argparse
from contextlib import ExitStack, closing
from pathlib import Path
import re
import struct
import tempfile

from bedrock_pair import connect_pair, start_world
from full_pack_encounters import PROTOCOL, Observer, asset
from java_profiles import wire_id
from prepare_flat import command, running, wait
from shared_resources import Fields

ARROW = wire_id(PROTOCOL, "entity_type", asset("entities.json")["arrow"]["id"])
COUNT = 512


class ArrowViewer(Observer):
    def __init__(self, *args):
        self.arrows = {}
        self.known = set()
        self.alive = set()
        self.removals = []
        super().__init__(*args)

    def receive(self):
        packet, data = super().receive()
        if packet == self.cb["add_entity"]:
            body = Fields(data.data[data.offset:])
            actor = body.vi()
            body.take(16)
            if body.vi() == ARROW:
                point = struct.unpack(">ddd", body.take(24))
                assert point not in self.arrows and actor not in self.known
                self.arrows[point] = actor
                self.alive.add(actor)
                self.known.add(actor)
        elif packet == self.cb["remove_entities"]:
            body = Fields(data.data[data.offset:])
            for _ in range(body.vi()):
                actor = body.vi()
                if actor in self.known:
                    assert actor in self.alive, ("duplicate removal", actor)
                    self.alive.remove(actor)
                    self.removals.append(actor)
        return packet, data

    def remove(self, selector, expected):
        start = len(self.removals)
        self.query("kill " + selector, rf"Killed {len(expected)} entities\b")
        self.wait_for(lambda: len(self.removals) >= start + len(expected), selector)
        assert self.removals[start:] == expected, selector


def bedrock_events(path):
    # The viewer writes one line per packet. Ignore an unfinished line while polling.
    with path.open(errors="replace") as log:
        text = log.read(256 * 1024 + 1)
    assert len(text) <= 256 * 1024, "unexpected arrow log size"
    text = text[:text.rfind("\n") + 1]
    adds = re.findall(r"^ARROW (-?\d+) (\S+)$", text, re.M)
    ids = {int(actor): float(x) for actor, x in adds}
    assert len(ids) == len(adds) <= COUNT
    removed = [int(actor) for actor in re.findall(r"^REMOVE (-?\d+)$", text, re.M) if int(actor) in ids]
    return ids, removed


def check(viewer, clients):
    command(viewer.process, "gamemode creative @a")
    command(viewer.process, "tp @a 8.5 -60 8.5")
    viewer.ready("overworld", 8, -60, 8)
    # Exact binary fractions let the wire positions identify the original selector order.
    points = [(10 + i / 128, -51, 8.5) for i in range(COUNT)]
    for i, (x, y, z) in enumerate(points):
        tag = "odd" if i % 2 else "even"
        command(viewer.process, f'summon minecraft:arrow {x} {y} {z} {{NoGravity:1b,Tags:["{tag}"]}}')
    arrows = "@e[type=minecraft:arrow]"
    viewer.query("execute if entity " + arrows, rf"Test passed\. Count: {COUNT}\b")
    viewer.wait_for(lambda: len(viewer.arrows) == COUNT, "arrow spawns")
    ids = [viewer.arrows[point] for point in points]
    for _, path, protocol in clients:
        viewer.wait_for(lambda: len(bedrock_events(path)[0]) == COUNT, ("Bedrock spawns", protocol))
    viewer.remove("@e[type=minecraft:arrow,tag=odd,sort=furthest,x=0,y=-51,z=8]", ids[::-2])
    assert viewer.alive == set(ids[::2])
    viewer.query("execute if entity " + arrows, rf"Test passed\. Count: {COUNT // 2}\b")
    for _, path, protocol in clients:
        viewer.wait_for(lambda: len(bedrock_events(path)[1]) >= COUNT // 2, ("Bedrock removals", protocol))
        spawned, removed = bedrock_events(path)
        assert [spawned[i] for i in removed] == [x for x, _, _ in points[::-2]], protocol
    viewer.remove(arrows, ids[::2])
    viewer.query("execute if entity " + arrows, "Test failed")
    command(viewer.process, "summon minecraft:iron_golem 9 -60 8")
    expected = [x for x, _, _ in points[::-2] + points[::2]]
    for client, path, protocol in clients:
        wait(client, path, "ARROWS_END", seconds=15)
        assert client.wait(timeout=10) == 0
        spawned, removed = bedrock_events(path)
        assert [spawned[i] for i in removed] == expected, protocol
    viewer.pump(0.1)
    assert not viewer.alive
    print(f"ARROW_ORDER java={PROTOCOL} bedrock=2225,2259 spawned={COUNT} reverse={COUNT // 2} remaining=0")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "legacy", "current"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O to check packet contents")
    with tempfile.TemporaryDirectory(prefix="arrow-order-") as tmp:
        root = Path(tmp)
        java, bedrock = start_world(root, java=True)
        log = root / "server.log"
        probes = [(2225, args.legacy), (2259, args.current)]
        with running(args.server, root, log) as process, ExitStack() as stack:
            logs = []
            try:
                clients = connect_pair(root, bedrock, probes, stack, "arrow-events", logs)
                for client, path, protocol in clients:
                    wait(client, path, f"ARROWS_READY {protocol}", seconds=20)
                with closing(ArrowViewer(java, process, log)) as viewer:
                    check(viewer, clients)
            except Exception:
                for path in logs:
                    print(path.name, path.read_text(errors="replace")[-800:])
                raise


if __name__ == "__main__":
    main()
