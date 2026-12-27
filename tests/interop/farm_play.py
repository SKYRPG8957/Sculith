"""Milk three animals and grow cane from Bedrock with both Java codecs watching."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import re
import struct
import subprocess
from tempfile import TemporaryDirectory
import time

from java_native import NativeJava, setup
from java_profiles import wire_id
from prepare_flat import command, running, wait
from shared_resources import ROOT, free_port
from teleport_chunks import confirm_position


ANIMALS = {"goat": (6.5, 8.5), "cow": (8.5, 6.5), "mooshroom": (10.5, 8.5)}
ENTITIES = json.loads((ROOT / "assets/entities.json").read_text())
CANE = next(block["default_state_id"]
            for block in json.loads((ROOT / "assets/blocks.json").read_text())["blocks"]
            if block["name"] == "sugar_cane")
COLUMN = range(-60, -56)
POSITIONS = {(8 << 38) | (10 << 12) | (y & 4095): y for y in COLUMN}
LOCAL = {(8 << 8) | (10 << 4) | (y & 15): y for y in COLUMN}
SECTION = (-60 >> 4) & 0xfffff  # chunk (0, 0)


def packed_change(fields):
    # Section entries are VarLongs. Their low 12 bits hold the local X/Z/Y.
    value = 0
    for shift in range(0, 70, 7):
        byte = fields.take(1)[0]
        value |= (byte & 127) << shift
        if byte < 128:
            return value
    raise ValueError("oversized section update")


class Observer:
    def __init__(self, client, protocol):
        self.client = client
        self.protocol = protocol
        self.types = {wire_id(protocol, "entity_type", ENTITIES[name]["id"]): name
                      for name in ANIMALS}
        self.cane = wire_id(protocol, "block_state", CANE)
        self.actors = {}
        self.column = {}
        self.position = None
        self.pong = None

    def consume(self):
        client = self.client
        cb = client.profile["clientbound"]["play"]
        sb = client.profile["serverbound"]["play"]
        packet, fields = client.receive()
        if packet == cb["disconnect"]:
            raise RuntimeError(f"Java {self.protocol} disconnected")
        if packet == cb["keep_alive"]:
            client.send(sb["keep_alive"], fields.rest())
        elif packet == cb["chunk_batch_finished"]:
            client.send(sb["chunk_batch_received"], struct.pack(">f", 10.0))
        elif packet == cb["player_position"]:
            self.position = confirm_position(client, fields)
        elif packet == cb["pong_response"]:
            self.pong = fields.rest()
        elif packet == cb["add_entity"]:
            actor = fields.vi()
            fields.take(16)
            name = self.types.get(fields.vi())
            if name:
                x, _, z = struct.unpack(">ddd", fields.take(24))
                if (x, z) != ANIMALS[name] or name in self.actors:
                    raise ValueError(("unexpected animal", name, actor, x, z))
                self.actors[name] = actor
        elif packet == cb["remove_entities"]:
            removed = {fields.vi() for _ in range(fields.vi())}
            if removed.intersection(self.actors.values()):
                raise ValueError(("animal removed during play", removed))
        elif packet == cb["block_update"]:
            y = POSITIONS.get(struct.unpack(">Q", fields.take(8))[0])
            if y is not None:
                self.column[y] = fields.vi()
        elif packet == cb["section_blocks_update"]:
            if struct.unpack(">Q", fields.take(8))[0] == SECTION:
                for _ in range(fields.vi()):
                    update = packed_change(fields)
                    y = LOCAL.get(update & 4095)
                    if y is not None:
                        self.column[y] = update >> 12

    def until(self, ready):
        deadline = time.monotonic() + 10
        while not ready() and time.monotonic() < deadline:
            self.client.socket.settimeout(max(.01, deadline - time.monotonic()))
            try:
                self.consume()
            except TimeoutError:
                break
        if not ready():
            raise RuntimeError(("missing Java observation", self.protocol, self.position,
                                self.actors, self.column, self.cane))

    def confirm(self, actors, height):
        nonce = struct.pack(">q", 8100 + height)
        self.pong = None
        self.client.send(self.client.profile["serverbound"]["play"]["ping_request"], nonce)
        self.until(lambda: self.pong == nonce)
        expected = {y: self.cane for y in COLUMN[:height]}
        actual = {y: state for y, state in self.column.items() if state}
        if self.actors != actors or actual != expected:
            raise ValueError(("Java mismatch", self.protocol, actors, self.actors, expected, actual))


def exercise(root, server, probe, protocol):
    port, bedrock = free_port(), free_port()
    while bedrock == port:
        bedrock = free_port()
    setup(root, port, {
        # This survival farm sits within the default spawn radius.
        ("", "spawn_protection"): "0",
        ("networking.bedrock", "enabled"): "true",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{bedrock}"),
        ("networking.bedrock", "view_distance"): "2",
        ("networking.bedrock", "simulation_distance"): "2",
    })
    wire = root / "farm.log"
    with running(server, root, root / "server.log") as service, ExitStack() as stack:
        command(service, "defaultgamemode survival")
        command(service, "gamerule minecraft:random_tick_speed 0")
        observers = []
        for java, z in ((777, 8.5), (778, 10.5), (779, 9.5)):
            client = NativeJava(port, java, known=False)
            stack.callback(client.socket.close)
            client.configure()
            client.join()
            observer = Observer(client, java)
            observers.append(observer)
            command(service, f"tp {client.name} 12.5 -60 {z}")
            observer.until(lambda: observer.position == (12.5, -60, z))
        command(service, "fill 5 -61 5 13 -61 12 minecraft:dirt")
        command(service, "setblock 8 -61 11 minecraft:water")
        output = stack.enter_context(wire.open("w"))
        native = stack.enter_context(subprocess.Popen(
            [str(probe.resolve(strict=True)), f"http://127.0.0.1:{bedrock}", "--farm-play"],
            cwd=root, stdin=subprocess.PIPE, stdout=output, stderr=subprocess.STDOUT, text=True,
        ))
        stack.callback(native.terminate)
        try:
            wait(native, wire, "SPAWN ", seconds=22)
            wait(service, root / "server.log", "FarmNative joined the game", seconds=12)
            command(service, "tp FarmNative 8.5 -60 8.5")
            wait(native, wire, f"FARM_AT protocol={protocol} ", seconds=16)
            command(service, "give FarmNative minecraft:bucket 6")
            command(service, "give FarmNative minecraft:bone_meal 2")
            wait(native, wire, "FARM_READY", seconds=18)
            for name, (x, z) in ANIMALS.items():
                command(service, f"summon minecraft:{name} {x} -60 {z} {{NoAI:1b,Age:0}}")
            command(service, "setblock 8 -60 10 minecraft:sugar_cane")
            wait(native, wire, "FARM_TARGETS ", seconds=16)
            actors = re.findall(r"^FARM_ACTOR minecraft:(\w+) (\d+)$", wire.read_text(), re.M)
            ids = {name: int(actor) for name, actor in actors}
            if len(actors) != 3 or set(ids) != set(ANIMALS) or len(set(ids.values())) != 3:
                raise ValueError(("unexpected Bedrock animals", actors))
            for view in observers:
                view.until(lambda: len(view.actors) == 3 and view.column.get(-60) == view.cane)
                view.confirm(ids, 1)

            command(native, "play")
            wait(native, wire, "FARM_GROWN", seconds=24)
            for view in observers:
                view.until(lambda: view.column.get(-59) == view.column.get(-58) == view.cane)
                view.confirm(ids, 3)
            command(native, "repeat")
            if native.wait(timeout=14) or f"FARM_PASS protocol={protocol} milk=6 meal=1" not in wire.read_text():
                raise RuntimeError("missing final Bedrock inventory")
            for view in observers:
                view.confirm(ids, 3)
        finally:
            print(wire.read_text(errors="replace")[-2400:], flush=True)
    print(f"FARM_SHARED_PASS bedrock={protocol} java=777,778,779 actors={ids} cane=1->3->3")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "legacy", "current"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    for protocol, probe in ((2225, args.legacy), (2259, args.current)):
        with TemporaryDirectory(prefix=f"farm-{protocol}-") as tmp:
            exercise(Path(tmp), args.server, probe, protocol)


if __name__ == "__main__":
    main()
