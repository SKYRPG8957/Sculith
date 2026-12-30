"""Check one frozen world with Java 26.3, 26.4 and 26.4.1 observers.

Run: python3 tests/interop/java_falling_wire.py /path/to/sculith

The falling state IDs come from the official blocks reports for dry,
downward-facing tips. Paper 26.4.1 build 94 produces 18 points of damage
at this height for both materials. Only 26.4+ knows the icicle event.
"""
import argparse
from contextlib import ExitStack
from pathlib import Path
import struct
import tempfile
import time

from java_native import NativeJava, play_packets, setup
from prepare_flat import command, running, wait
from shared_resources import free_port


class Observer(NativeJava):
    def __init__(self, port, protocol):
        super().__init__(port, protocol, True)
        self.tips = []
        self.events = []
        self.surfaces = []

    def spawn(self, fields):
        fields.vi()
        fields.take(16)
        if fields.vi() != 52:  # falling_block
            return
        x, y, z = struct.unpack(">ddd", fields.take(24))
        velocity = fields.take(1)[0]
        if velocity:
            fields.take(5)
            if velocity & 4:
                fields.vi()
        fields.take(3)
        self.tips.append((x, y, z, fields.vi()))
        assert not fields.rest()

    def sound(self, fields):
        event = fields.vi()
        if event == 0:
            event = fields.text()
            if fields.take(1) == b"\x01":
                fields.take(4)
        fields.vi()  # category
        x, _, z, volume, pitch = struct.unpack(">iiiff", fields.take(20))
        fields.take(8)
        assert not fields.rest()
        if (x, z) == (100, 36) and (volume, pitch) == (0.5, 0.75):
            self.surfaces.append(event)

    def collect(self):
        cb = self.profile["clientbound"]["play"]
        marker = struct.pack(">q", self.protocol)
        self.send(self.profile["serverbound"]["play"]["ping_request"], marker)
        for packet, fields in play_packets(self, deadline=time.monotonic() + 15):
            if packet == cb["pong_response"] and fields.rest() == marker:
                return
            if packet == cb["add_entity"]:
                self.spawn(fields)
            elif packet == cb["level_event"]:
                event, pos, data, distant = struct.unpack(">iQi?", fields.take(17))
                if event in (1045, 1055):
                    assert not fields.rest() and data == 0 and not distant
                    self.events.append((pos >> 38, event))
            elif packet == cb["sound"]:
                self.sound(fields)
        raise AssertionError(("missing pong", self.protocol))

    def verify(self):
        ice, point = (35650, 35690) if self.current else (33573, 33573)
        assert sorted(self.tips) == [(3.5, -55.0, 4.5, ice), (8.5, -55.0, 4.5, point)], self.tips
        assert sorted(self.events) == ([(3, 1055), (8, 1045)] if self.current else [(3, 1045), (8, 1045)]), self.events
        # Sound holders encode the registry ID plus one, or zero and an inline name.
        assert self.surfaces == (["minecraft:block.packed_ice.fall"] if self.current else [726]), self.surfaces


def check(server, root):
    port = free_port()
    log = root / "server.log"
    setup(root, port, {("logging", "color"): "false"})
    with running(server, root, log) as process, ExitStack() as stack:
        clients = []
        for protocol in (779, 778, 777):
            client = Observer(port, protocol)
            stack.callback(client.socket.close)
            client.configure()
            client.join()
            client.socket.settimeout(15)
            clients.append(client)
        for line in ("gamemode creative @a", "tp @a 0 -60 0", "tick freeze"):
            command(process, line)
        wait(process, log, "The game is frozen", seconds=10)
        command(process, "fill 1 -60 1 14 -60 6 minecraft:stone")
        for x, name in ((3, "icicle"), (8, "pointed_dripstone")):
            command(process, f"summon iron_golem {x}.5 -59 4.5 "
                    f'{{NoAI:1b,PersistenceRequired:1b,Health:100.0f,Tags:["target{x}"]}}')
            command(process, f"setblock {x} -54 4 minecraft:stone")
            attached = ",attached=true" if name == "icicle" else ""
            command(process, f"setblock {x} -55 4 minecraft:{name}[vertical_direction=down,"
                    f"thickness=tip,waterlogged=false{attached}] strict")
        # The walled lane keeps the pig above one block throughout its fall.
        command(process, "fill 11 -59 3 13 -51 5 minecraft:glass")
        command(process, "fill 12 -59 4 12 -51 4 minecraft:air")
        command(process, "setblock 12 -60 4 minecraft:packed_ice")
        command(process, "summon pig 12.5 -52 4.5 {PersistenceRequired:1b}")
        for x in (3, 8):
            command(process, f"setblock {x} -54 4 minecraft:air")
        start = log.stat().st_size
        command(process, "tick sprint 40t")
        wait(process, log, "Tick sprint completed after 40 ticks", start, 30)
        for client in clients:
            client.collect()
            print(f"Java {client.protocol} falling={client.tips} land={client.events} "
                  f"surface={client.surfaces}", flush=True)
        for client in clients:
            client.verify()
        for x in (3, 8):
            start = log.stat().st_size
            command(process, f"data get entity @e[type=iron_golem,tag=target{x},limit=1] Health 1000")
            wait(process, log, "after scale factor of 1000.00 is 82000", start, 5)
    print("PASS Java 779/778/777 falling tips, landing events, golem damage and packed ice sounds")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    if not __debug__:
        cli.error("Java client checks require Python without -O")
    with tempfile.TemporaryDirectory(prefix="java-falling-wire-") as tmp:
        check(args.server.resolve(strict=True), Path(tmp))


if __name__ == "__main__":
    main()
