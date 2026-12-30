"""Check a curing zombie villager and a freezing zombie on one full-pack server.

Run: python3 tests/interop/java_zombie_wire.py /path/to/sculith

IDs follow Mojang's 26.3, 26.4 and 26.4.1 server jars. Check registration
order with javap -c -p on EntityTypes, EntityDataSerializers, VillagerType
and VillagerProfession. Zombie defines one extra Boolean after drowning
in 26.4, before ZombieVillager defines its three additional accessors.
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


# Zombie villager, zombie, converted entity (legacy zombie fallback), cure index.
LAYOUTS = {777: (157, 154, 154, 19), 778: (159, 156, 57, 20), 779: (159, 156, 57, 20)}
BOOLEAN, VILLAGER_DATA = 8, 18


def metadata(fields):
    """Decode complete entries, including the cure's Strength particle list."""
    result = {}
    assert 0 < len(fields.data) - fields.offset <= 512
    while (key := fields.take(1)[0]) != 255:
        assert key <= 22 and key not in result, (key, result)
        kind = fields.vi()
        if kind in (0, BOOLEAN):
            value = fields.take(1)[0]
            assert kind != BOOLEAN or value in (0, 1)
        elif kind in (1, 20):
            value = fields.vi()
        elif kind == 3:
            value = fields.take(4)
        elif kind == 17:
            count = fields.vi()
            assert count <= 1
            value = [(fields.vi(), fields.take(4)) for _ in range(count)]
        elif kind == VILLAGER_DATA:
            value = (fields.vi(), fields.vi(), fields.vi())
        else:
            raise AssertionError(("unexpected metadata serializer", key, kind))
        result[key] = kind, value
    assert not fields.rest()
    return {key: value for key, value in result.items() if key >= 19}


class Observer(NativeJava):
    def __init__(self, port, protocol):
        super().__init__(port, protocol, True)
        self.patient_type, self.zombie_type, self.converted_type, self.cure = LAYOUTS[protocol]
        self.patient = None
        self.zombies = []
        self.removed = set()
        self.patient_frames = []
        self.zombie_flags = []

    def collect(self, ticks):
        # The pong fences all updates from this sprint while simulation is frozen.
        cb = self.profile["clientbound"]["play"]
        marker = struct.pack(">q", ticks)
        self.send(self.profile["serverbound"]["play"]["ping_request"], marker)
        for packet, fields in play_packets(self, deadline=time.monotonic() + 10):
            if packet == cb["pong_response"] and fields.rest() == marker:
                return
            if packet == cb["add_entity"]:
                actor = fields.vi()
                fields.take(16)
                kind = fields.vi()
                if kind == self.patient_type:
                    assert self.patient is None
                    self.patient = actor
                elif kind in (self.zombie_type, self.converted_type):
                    assert len(self.zombies) < 2, (self.protocol, self.zombies, actor, kind)
                    self.zombies.append((actor, kind))
            elif packet == cb["remove_entities"]:
                count = fields.vi()
                assert count <= 128
                gone = {fields.vi() for _ in range(count)}
                assert not fields.rest()
                self.removed.update(actor for actor, _ in self.zombies if actor in gone)
            elif packet == cb["set_entity_data"]:
                actor = fields.vi()
                if actor == self.patient:
                    if frame := metadata(fields):
                        self.patient_frames.append(frame)
                elif any(actor == entity for entity, _ in self.zombies):
                    if frame := metadata(fields):
                        self.zombie_flags.append((actor, frame))
        raise AssertionError(("missing sprint pong", self.protocol, ticks))

    def check_patient(self):
        expected = {self.cure: (BOOLEAN, 1), self.cure + 1: (VILLAGER_DATA, (4, 9, 3)),
                    self.cure + 2: (BOOLEAN, 1)}
        # Spawn and non-default snapshots can split fields. Reject a bad frame
        # even if a subsequent one would overwrite it with the correct value.
        allowed = expected | ({19: (BOOLEAN, 0)} if self.current else {})
        actual = {}
        for row in self.patient_frames:
            assert row.items() <= allowed.items(), (self.protocol, row, allowed)
            actual.update(row)
        assert expected.items() <= actual.items(), (self.protocol, actual, expected)

    def check_conversion(self):
        kinds = [kind for _, kind in self.zombies]
        assert kinds == [self.zombie_type, self.converted_type], (self.protocol, self.zombies)
        original, replacement = (entity for entity, _ in self.zombies)
        assert self.removed == {original} and replacement != original, (self.protocol, self.removed)
        if self.current:
            assert (original, {19: (BOOLEAN, 1)}) in self.zombie_flags, (self.protocol, self.zombie_flags[:5])
            for actor, row in self.zombie_flags:
                assert set(row) == {19} and row[19][0] == BOOLEAN, (self.protocol, actor, row)
                assert actor != replacement or row[19][1] == 0, (self.protocol, actor, row)
        else:
            assert not self.zombie_flags, (self.protocol, self.zombie_flags[:5])
        return self.patient, original, replacement


def check(server, root):
    port = free_port()
    log = root / "server.log"
    setup(root, port, {("logging", "color"): "false"})
    with running(server, root, log) as process, ExitStack() as stack:
        clients = []
        for protocol in LAYOUTS:
            client = Observer(port, protocol)
            stack.callback(client.socket.close)
            client.configure()
            client.join()
            client.socket.settimeout(10)
            clients.append(client)
        for line in ("difficulty normal", "time set midnight", "gamemode creative @a",
                     "tp @a 0 -60 0", "tick freeze"):
            command(process, line)
        wait(process, log, "The game is frozen", seconds=10)
        # Keep AI enabled on the zombie. The narrow cell holds it in powder snow.
        command(process, "fill 4 -60 4 6 -58 6 minecraft:stone")
        command(process, "fill 5 -60 5 5 -59 5 minecraft:powder_snow")
        command(process, "summon minecraft:zombie 5.5 -60 5.5 {PersistenceRequired:1b}")
        command(process, "summon minecraft:zombie_villager 3.5 -60 5.5 "
                '{NoAI:1b,ConversionTime:1200,VillagerDataFinalized:1b,'
                'VillagerData:{type:"minecraft:snow",profession:"minecraft:librarian",level:3}}')
        # Observe both sides of the 140-tick exposure + 300-tick conversion.
        for ticks in (170, 300):
            start = log.stat().st_size
            command(process, f"tick sprint {ticks}t")
            wait(process, log, f"Tick sprint completed after {ticks} ticks", start, 30)
            if ticks == 170:
                command(process, "execute at @e[type=minecraft:zombie] "
                        "if block ~ ~ ~ minecraft:powder_snow run time query gametime")
                wait(process, log, "The game time is ", start, 5)
            for client in clients:
                client.collect(ticks)
                if ticks == 170:
                    assert len(client.zombies) == 1 and client.patient is not None, client.protocol
        for client in clients:
            print(f"Java {client.protocol} patient={client.patient} frames={client.patient_frames[:5]} "
                  f"zombies={client.zombies} flags={client.zombie_flags[:5]} "
                  f"removed={sorted(client.removed)}", flush=True)
        for client in clients:
            client.check_patient()
        identities = {client.check_conversion() for client in clients}
        assert len(identities) == 1, identities
    print("PASS Java 777/778/779 zombie villager metadata and Frostbite conversion")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    if not __debug__:
        cli.error("Java client checks require Python without -O")
    with tempfile.TemporaryDirectory(prefix="java-zombie-wire-") as tmp:
        check(args.server.resolve(strict=True), Path(tmp))


if __name__ == "__main__":
    main()
