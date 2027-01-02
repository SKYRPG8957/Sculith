"""Exercise all native Java codecs via one offline loopback test world."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import struct
import tempfile
import time

from java_profiles import PROFILES, VERSIONS, wire_id
from prepare_flat import command, running, wait
from teleport_chunks import confirm_position
from shared_resources import (
    Java, ROOT, enable_fixture_modules, free_port, read_nbt, string,
    varint, write_engine_settings,
)


def check_commands(fields):
    """Parse the 26.4 tree independently so a missing parser byte fails the probe."""
    count = fields.vi()
    assert 0 < count <= 65535
    parsers = set()
    for _ in range(count):
        flags = fields.take(1)[0]
        assert flags & 3 != 3
        for _ in range(fields.vi()):
            assert fields.vi() < count
        if flags & 8:
            assert fields.vi() < count
        if flags & 3:
            assert fields.text()
        if flags & 2:
            parser = fields.vi()
            assert parser <= 62
            parsers.add(parser)
            if parser in (12, 48, 60, 61):
                fields.take(1)
            elif parser in (11, 15, 24, 29, 58):
                mask = fields.take(1)[0]
                assert mask <= 3
                fields.take((8 if parser in (11, 29) else 4) * mask.bit_count())
            elif parser in (43, 45):
                assert fields.text()
            elif parser in (7, 8, 30, 31, 32, 50):
                assert fields.vi() == {7: 6, 8: 6, 30: 4, 31: 3, 32: 2, 50: 5}[parser]
        if flags & 16:
            assert fields.vi() in (0, 1, 2)
    assert fields.vi() < count and not fields.rest()
    assert {32, 58, 61} <= parsers


def check_tags(fields, registries, current):
    tags = set()
    for _ in range(fields.vi()):
        registry = fields.text()
        for _ in range(fields.vi()):
            name = fields.text()
            assert (registry, name) not in tags
            tags.add((registry, name))
            for _ in range(fields.vi()):
                index = fields.vi()
                if registry in registries:
                    assert index < len(registries[registry]), (registry, name, index)
    assert not fields.rest()
    if current:
        assert ("minecraft:item", "minecraft:sulfur_cube_archetype/cold") in tags
        assert any(key == "minecraft:block_sound_set" for key, _ in tags)


class NativeJava(Java):
    def __init__(self, port, protocol, known):
        self.name = f"Native{protocol}{int(known)}"
        super().__init__(port, self.name, protocol=protocol)
        self.protocol = protocol
        self.current = protocol in (778, 779)
        self.version = VERSIONS[protocol]
        self.profile = PROFILES[protocol]
        self.known = known
        self.center = self.position = None
        self.columns = set()

    def configure(self, offer=None):
        registries = {}
        received = selected = tagged = False
        for _ in range(256):
            packet, fields = self.receive()
            if packet == 2:
                raise AssertionError(("configuration disconnect", read_nbt(fields)))
            if packet == 9:
                assert not received and offer
                identifier = fields.take(16)
                url, digest = fields.text(), fields.text()
                required = fields.take(1) == b"\x01"
                if fields.take(1) == b"\x01":
                    read_nbt(fields)
                assert not fields.rest()
                self.send(6, identifier + varint(3))
                offer(url, digest, required)
                self.send(6, identifier + varint(4))
                self.send(6, identifier + varint(0))
                received = True
            elif packet == 15:
                assert not selected
                packs = [tuple(fields.text() for _ in range(3)) for _ in range(fields.vi())]
                core = ("minecraft", "core", self.version)
                assert core in packs and not fields.rest(), packs
                self.send(7, b"\x01" + b"".join(map(string, core)) if self.known else b"\0")
                selected = True
            elif packet == 7:
                registry = fields.text()
                assert registry not in registries
                entries = {}
                for _ in range(fields.vi()):
                    key = fields.text()
                    assert key not in entries
                    entries[key] = read_nbt(fields) if fields.take(1) == b"\x01" else None
                assert not fields.rest()
                registries[registry] = entries
            elif packet == 14:
                check_tags(fields, registries, self.current)
                tagged = True
            elif packet == 4:
                self.send(4, fields.rest())
            elif packet == 3:
                assert selected and tagged and received == bool(offer)
                assert ("minecraft:block_sound_set" in registries) == self.current
                assert ("minecraft:ice_caves" in registries["minecraft:worldgen/biome"]) == self.current
                if self.current:
                    assert (registries["minecraft:worldgen/biome"]["minecraft:ice_caves"] is None) == self.known
                songs = registries["minecraft:jukebox_song"]
                self.jukebox_songs = tuple(songs)
                self.registry_count = len(registries)
                assert tuple(registries["minecraft:world_clock"])[:2] == (
                    "minecraft:overworld", "minecraft:the_end",
                )
                flurry = "minecraft:flurry"
                assert (flurry in songs) == self.current, (self.name, list(songs))
                if self.current:
                    assert list(songs).index(flurry) == 22
                    assert (songs[flurry] is None) == self.known
                    if not self.known:
                        assert songs[flurry]["comparator_output"] == 7
                        assert songs[flurry]["length_in_seconds"] == 154
                self.send(3)
                return
        raise AssertionError("configuration did not finish")

    def handle_view(self, packet, fields):
        cb = self.profile["clientbound"]["play"]
        sb = self.profile["serverbound"]["play"]
        if packet == cb["keep_alive"]:
            self.send(sb["keep_alive"], fields.rest())
        elif packet == cb["player_position"]:
            self.position = confirm_position(self, fields)
            x, _, z = self.position
            self.center = int(x // 16), int(z // 16)
        elif packet == cb["level_chunk_with_light"]:
            self.columns.add(struct.unpack(">ii", fields.take(8)))
        elif packet == cb["chunk_batch_finished"]:
            self.send(sb["chunk_batch_received"], struct.pack(">f", 10.0))
        else:
            return False
        return True

    def join(self, *, peers=()):
        cb = self.profile["clientbound"]["play"]
        sb = self.profile["serverbound"]["play"]
        seen = set()
        spawned = set()
        ping = None
        for _ in range(2048):
            packet, fields = self.receive()
            seen.add(packet)
            if peers and packet == cb["add_entity"]:
                spawned.add(fields.vi())
            elif peers and packet in (cb["set_entity_data"], cb["set_equipment"]):
                actor = fields.vi()
                assert actor not in peers or actor in spawned, (
                    "peer data before spawn", self.version, actor, packet
                )
            if packet == cb["login"]:
                self.entity = struct.unpack(">i", fields.take(4))[0]
            if packet == cb["disconnect"]:
                raise AssertionError(("play disconnect", read_nbt(fields)))
            if packet == cb["commands"] and self.current:
                check_commands(fields)
            elif self.handle_view(packet, fields):
                if packet == cb["player_position"]:
                    self.send(sb["player_loaded"])
            elif packet == cb["pong_response"] and ping is not None and fields.rest() == ping:
                return
            if ping is None and all(cb[name] in seen for name in (
                "login", "player_position", "commands", "level_chunk_with_light"
            )):
                ping = struct.pack(">q", self.protocol)
                self.send(sb["ping_request"], ping)
        raise AssertionError(("missing play packets", seen))


def play_packets(client, *, deadline=None):
    cb = client.profile["clientbound"]["play"]
    for _ in range(2048):
        if deadline is not None and time.monotonic() >= deadline:
            break
        packet, fields = client.receive()
        if packet == cb["disconnect"]:
            raise AssertionError(("play disconnect", client.name, read_nbt(fields)))
        if not client.handle_view(packet, fields):
            yield packet, fields


def meal(fields):
    fields.take(4)  # health
    return fields.vi(), struct.unpack(">f", fields.take(4))[0]


def check_effects(process, clients):
    # Start every connection below full hunger. A login health packet cannot
    # satisfy the recovery check, even when it arrives after the first ping.
    command(process, "difficulty normal")
    command(process, "gamemode survival @a")
    command(process, "effect give @a minecraft:hunger 30 255")
    hungry = {}
    for client in clients:
        cb = client.profile["clientbound"]["play"]
        for packet, fields in play_packets(client):
            if packet == cb["set_health"]:
                food, saturation = meal(fields)
                if food < 20 and saturation == 0.0:
                    hungry[client.name] = food
                    break
        else:
            raise AssertionError(("hunger did not decrease", client.name))

    # Haste marks the last command. A one-tick saturation pulse can finish
    # on either side of that marker, depending on the command tick.
    for line in ("clear @a minecraft:hunger", "give @a minecraft:speed 30",
                 "give @a minecraft:freezing 45",
                 "clear @a minecraft:freezing", "clear @a minecraft:speed",
                 "give @a minecraft:saturation 1 255", "give @a minecraft:haste 10"):
        command(process, "effect " + line)

    for client in clients:
        cb = client.profile["clientbound"]["play"]
        own = []
        meals = []
        markers = 0
        for packet, fields in play_packets(client):
            if packet == cb["set_health"]:
                meals.append(meal(fields))
            if packet in (cb["update_mob_effect"], cb["remove_mob_effect"]):
                actor, effect = fields.vi(), fields.vi()
                assert client.current or effect < 40, (client.version, actor, effect)
                if actor != client.entity:
                    continue
                added = packet == cb["update_mob_effect"]
                if (effect, added) == (2, True):
                    markers += 1
                else:
                    if (effect, added) == (22, True):
                        assert (fields.vi(), fields.vi()) == (255, 1)
                    own.append((effect, added))
            if markers and (22, False) in own and (20, 20.0) in meals:
                break
        assert markers == 1, ("haste marker", client.version, markers, own)
        expected = [(16, False), (0, True)]
        if client.current:
            expected += [(40, True), (40, False)]
        expected += [(0, False), (22, True), (22, False)]
        assert own == expected, (client.version, client.entity, own)
        assert (20, 20.0) in meals, (client.version, "missing saturation update", meals)
        print(f"PASS Java {client.version} instant saturation and player effects {own} "
              f"known_core={client.known} food={hungry[client.name]}->20 saturation=0->20")


def check_rules(process, log, client):
    offset = log.stat().st_size
    command(process, f"op {client.name}")
    wait(process, log, f"Made {client.name} a server operator", offset)
    # The registration order of these two rules differs from alphabetical order.
    for index, rule in ((5, "command_blocks_work"), (6, "command_block_output")):
        for value in ("false", "true"):
            offset = log.stat().st_size
            client.send(client.profile["serverbound"]["play"]["set_game_rule"],
                        varint(1) + varint(index) + string(value))
            wait(process, log, f"{client.name} set gamerule {rule} to {value}", offset)
    print(f"PASS Java {client.version} game rule registry IDs")


def flush_views(clients, marker, section=None):
    # Fence queued traffic on each connection before starting another edit.
    for client in clients:
        client.send(client.profile["serverbound"]["play"]["ping_request"], marker)
    for client in clients:
        cb = client.profile["clientbound"]["play"]
        for packet, fields in play_packets(client):
            if packet == cb["pong_response"] and fields.rest() == marker:
                break
            if section is not None and packet == cb["section_blocks_update"]:
                assert fields.take(8) != section, ("duplicate fill", client.name)
        else:
            raise AssertionError(("missing fill pong", client.name, marker))


def receive_section(client, section):
    update = client.profile["clientbound"]["play"]["section_blocks_update"]
    for packet, fields in play_packets(client):
        if packet == update and fields.take(8) == section:
            return fields
    raise AssertionError(("missing section update", client.name, section.hex()))


def check_section(client, fields, state):
    expected = wire_id(client.protocol, "block_state", state)
    count = fields.vi()
    assert count == 4096, ("fill count", client.name, count)
    seen = bytearray(count)
    for _ in range(count):
        local, actual = fields.section_change()
        assert actual == expected, ("fill state", client.name, local, actual, expected)
        assert not seen[local], ("duplicate fill index", client.name, local)
        seen[local] = 1
    assert all(seen) and not fields.rest(), ("incomplete or trailing fill data", client.name)


def fill_logged(process, log, offset):
    wait(process, log, "Successfully filled 4096 block(s)", offset, interval=0.001)
    return time.monotonic_ns()


def check_fills(process, log, clients):
    profiles = {(c.protocol, c.known) for c in clients}
    assert profiles == {(p, known) for p in PROFILES for known in (True, False)}, profiles
    states = {block["name"]: block["default_state_id"]
              for block in json.loads((ROOT / "assets/blocks.json").read_text())["blocks"]
              if block["name"] in ("stone", "air")}
    flush_views(clients, b"fillprep")
    # Use a player center that every observer actually received on this login.
    shared = set.intersection(*(client.columns for client in clients))
    column = next((c.center for c in reversed(clients) if c.center in shared), None)
    assert column is not None, ("no shared player center", [c.center for c in clients])
    cx, cz = column
    x, y, z = cx * 16, 80, cz * 16
    section = struct.pack(">Q", ((cx & 0x3fffff) << 42) | ((cz & 0x3fffff) << 20) | (y >> 4))
    # Observe the log independently. Collect every frame before inspecting
    # 4096 records per viewer so decoding does not inflate the receipt time.
    with ThreadPoolExecutor(max_workers=1) as console:
        for material, marker in (("stone", b"fillrock"), ("air", b"filldone")):
            line = f"fill {x} {y} {z} {x + 15} {y + 15} {z + 15} minecraft:{material}"
            offset = log.stat().st_size
            start = time.monotonic_ns()
            command(process, line)
            logged = console.submit(fill_logged, process, log, offset)
            packets = [receive_section(client, section) for client in clients]
            received_ms = (time.monotonic_ns() - start) / 1e6
            console_ms = (logged.result() - start) / 1e6
            for client, fields in zip(clients, packets):
                check_section(client, fields, states[material])
            flush_views(clients, marker, section)
            protocols = ",".join(map(str, sorted(PROFILES)))
            print(f"JAVA_FILL_RESULT material={material} blocks=4096 clients={len(clients)} "
                  f"protocols={protocols} console_ms={console_ms:.2f} all_clients_ms={received_ms:.2f}")
    return x + 8, y, z + 8


def check_jukebox(process, clients, position):
    # All viewers stay connected while a single chest toggles playlist_mode.
    x, y, z = position
    pos = struct.pack(">Q", ((x & 0x3ffffff) << 38) | ((z & 0x3ffffff) << 12) | (y & 0xfff))
    section = struct.pack(">Q", (((x >> 4) & 0x3fffff) << 42)
                          | (((z >> 4) & 0x3fffff) << 20) | ((y >> 4) & 0xfffff))
    local = ((x & 15) << 8) | ((z & 15) << 4) | (y & 15)

    def expect(client, expected):
        cb = client.profile["clientbound"]["play"]
        for packet, fields in play_packets(client):
            states = []
            if packet == cb["block_update"] and fields.take(8) == pos:
                states.append(fields.vi())
            elif packet == cb["section_blocks_update"] and fields.take(8) == section:
                count = fields.vi()
                assert count <= 4096, ("section count", client.name, count)
                for _ in range(count):
                    offset, state = fields.section_change()
                    if offset == local:
                        states.append(state)
                assert not fields.rest(), ("trailing section data", client.name)
            if states:
                assert states == [expected], ("jukebox", client.name, states, expected)
                return
        raise AssertionError(("missing jukebox state", client.name, expected))

    for height, block, wire in ((y, "jukebox", 9047), (y + 1, "chest", 9046), (y + 1, "air", 9047)):
        command(process, f"setblock {x} {height} {z} minecraft:{block}")
        for client in clients:
            expect(client, wire if client.current else 8634)
    command(process, f"setblock {x} {y} {z} minecraft:air")
    for client in clients:
        expect(client, 0)
    flush_views(clients, b"jukedone")
    print("PASS Java jukebox registry, chest attachment and removal on all native protocols")


def open_beacon(client, position):
    cb = client.profile["clientbound"]["play"]
    x, y, z = position
    packed = (x & 0x3ffffff) << 38 | (z & 0x3ffffff) << 12 | (y & 0xfff)
    # Main hand, top face, hit centre, neither inside the block nor against the border.
    click = struct.pack(">BQBfffBBB", 0, packed, 1, 0.5, 1.0, 0.5, 0, 0, 1)
    client.send(client.profile["serverbound"]["play"]["use_item_on"], click)
    window = revision = None
    props = {}
    for packet, fields in play_packets(client, deadline=time.monotonic() + 10):
        if packet == cb["open_screen"]:
            window, menu = fields.vi(), fields.vi()
            assert window > 0 and menu == (10 if client.current else 9), (client.name, window, menu)
        elif packet == cb["container_set_content"] and fields.vi() == window:
            revision = fields.vi()
            assert fields.vi() == 37 and fields.vi() == 0, ("beacon slots", client.name)
        elif packet == cb["container_set_data"] and fields.vi() == window:
            key, value = struct.unpack(">hh", fields.rest())
            props[key] = value
        if revision is not None and props == {0: 4, 1: 0, 2: 0}:
            return window, revision
    raise AssertionError(("incomplete beacon", client.name, window, revision, props))


def check_beacon(process, log, clients, position):
    # The previous test emptied the space above this shared column.
    x, y, z = position
    payer = next(c for c in clients if c.protocol == 779 and not c.known)
    offset = log.stat().st_size
    command(process, f"fill {x-4} {y-4} {z-4} {x+4} {y-1} {z+4} minecraft:iron_block")
    command(process, f"setblock {x} {y} {z} minecraft:beacon")
    command(process, f"give {payer.name} minecraft:emerald 1")
    destinations = {}
    for i, client in enumerate(clients):
        dx, dz = 2 * (i % 3 - 1), 2 if i >= 3 else -2
        px, pz = x + dx + 0.5, z + dz + 0.5
        destinations[client] = px, y, pz
        command(process, f"tp {client.name} {px} {y} {pz}")
    command(process, f"execute if block {x} {y} {z} minecraft:beacon run time query gametime")
    wait(process, log, "The game time is ", offset, 10)
    flush_views(clients, b"beacontp")
    # Let each client acknowledge its teleport before interacting.
    flush_views(clients, b"beaconok")
    menus = {}
    for client in clients:
        assert client.position == destinations[client], (client.name, client.position)
        menus[client] = open_beacon(client, position)

    # Quick-move one emerald from the first hotbar slot. Select Speed II.
    window, revision = menus[payer]
    sb = payer.profile["serverbound"]["play"]
    payer.send(sb["container_click"], varint(window) + varint(revision) + bytes([0, 28, 0, 1, 0, 0]))
    payer.send(sb["set_beacon"], bytes([1, 0, 1, 0]))
    for client in clients:
        cb = client.profile["clientbound"]["play"]
        pulses = []
        for packet, fields in play_packets(client, deadline=time.monotonic() + 12):
            if packet != cb["update_mob_effect"] or fields.vi() != client.entity or fields.vi() != 0:
                continue
            pulses.append((fields.vi(), fields.vi(), fields.take(1)[0]))
            if len(pulses) == 2:
                break
        # First application blends. The next 80-tick pulse extends the same effect.
        assert pulses == [(1, 340, 15), (1, 340, 7)], (client.name, pulses)
        client.send(client.profile["serverbound"]["play"]["container_close"], varint(menus[client][0]))
    flush_views(clients, b"beacondn")
    print(f"JAVA_BEACON_PASS clients={len(clients)} payer={payer.name} levels=4 speed=2 ticks=340 flags=15,7")


def dispenser_slots(client):
    # Named behavior, explicit removal, and an empty action list are distinct.
    # Legacy viewers receive ordinary stone in all three slots.
    return {
        0: b"\x01\x01\x01\x00\x2d\x08\x00\x0dminecraft:tnt",
        1: b"\x01\x01\x00\x01\x2d",
        2: b"\x01\x01\x01\x00\x2d\x09\x00\x00\x00\x00\x00",
    } if client.current else dict.fromkeys(range(3), b"\x01\x01\x00\x00")


def playlist_window(client, position, *, restored=False):
    x, y, z = position
    packed = (x & 0x3ffffff) << 38 | (z & 0x3ffffff) << 12 | ((y + 1) & 0xfff)
    cb = client.profile["clientbound"]["play"]
    click = struct.pack(">BQBfffBBB", 0, packed, 1, 0.5, 1.0, 0.5, 0, 0, 2)
    client.send(client.profile["serverbound"]["play"]["use_item_on"], click)
    window = None
    contents = False
    props = {}
    for packet, fields in play_packets(client, deadline=time.monotonic() + 10):
        if packet == cb["open_screen"]:
            window, menu = fields.vi(), fields.vi()
            assert window > 0 and menu == (8 if client.current else 2), ("playlist", client.name, window, menu)
        elif packet == cb["container_set_content"] and fields.vi() == window:
            fields.vi()
            assert fields.vi() == 63, ("playlist slots", client.name)
            if restored:
                for slot, encoded in dispenser_slots(client).items():
                    got = fields.take(len(encoded))
                    assert got == encoded, ("restored dispenser", client.name, slot, got.hex())
            else:
                # Slots 0 through 5 are empty. Slot 6 holds one unmodified stone.
                assert fields.take(6) == bytes(6), ("playlist prefix", client.name)
                assert fields.take(4) == bytes((1, 1, 0, 0)), ("playlist seed", client.name)
            contents = True
        elif packet == cb["container_set_data"] and fields.vi() == window:
            key, value = struct.unpack(">hh", fields.rest())
            props[key] = value
        if contents and (restored or props == ({0: -1} if client.current else {})):
            return window
    raise AssertionError(("missing playlist menu", client.name, window, props))


def check_saved_playlist(server, root, port, position):
    log = root / "playlist-restart.log"
    x, y, z = position
    with running(server, root, log) as process:
        clients = []
        try:
            for protocol in PROFILES:
                client = NativeJava(port, protocol, True)
                clients.append(client)
                client.configure()
                client.join()
            for index, client in enumerate(clients):
                command(process, f"tp {client.name} {x+index-0.5} {y} {z+2.5}")
            flush_views(clients, b"diskread")
            for client in clients:
                window = playlist_window(client, position, restored=True)
                client.send(client.profile["serverbound"]["play"]["container_close"], varint(window))
            flush_views(clients, b"diskdone")
            print(f"JAVA_PLAYLIST_RESTORE_PASS clients={len(clients)} slots=3")
        finally:
            for client in clients:
                client.socket.close()


def check_playlist(process, log, clients, position):
    # Reuse the beacon platform and the connected viewers on each native protocol.
    x, y, z = position
    offset = log.stat().st_size
    command(process, f"setblock {x} {y} {z} minecraft:jukebox")
    command(process, f"setblock {x} {y+1} {z} minecraft:chest")
    # An empty slot can go empty -> disc -> empty within one inventory sync.
    # Start with a non-playable item so every viewer must receive the clear.
    command(process, f"item replace block {x} {y+1} {z} container.6 with minecraft:stone")
    command(process, f"execute if block {x} {y} {z} minecraft:jukebox[playlist_mode=true] run time query gametime")
    wait(process, log, "The game time is ", offset, 10)
    flush_views(clients, b"playlist")
    windows = {client: playlist_window(client, position) for client in clients}

    command(process, f"item replace block {x} {y+1} {z} container.6 with minecraft:music_disc_13")
    for client in clients:
        cb = client.profile["clientbound"]["play"]
        # Both editions of the menu see the same disc taken from the chest. Only
        # the new Java layout receives the cursor used to select the next disc.
        empty = updated = False
        for packet, fields in play_packets(client, deadline=time.monotonic() + 10):
            if packet == cb["container_set_slot"] and fields.vi() == windows[client]:
                fields.vi()
                if struct.unpack(">h", fields.take(2))[0] == 6 and fields.vi() == 0:
                    empty = True
            elif packet == cb["container_set_data"] and fields.vi() == windows[client]:
                assert client.current and struct.unpack(">hh", fields.rest()) == (0, 6), client.name
                updated = True
            if empty and (updated or not client.current):
                break
        else:
            raise AssertionError(("missing disc rotation", client.name, empty, updated))
    patches = ('dispense_behavior="minecraft:tnt"', "!dispense_behavior", "dispense_behavior=[]")
    for slot, patch in enumerate(patches):
        command(process, f"item replace block {x} {y+1} {z} container.{slot} with minecraft:stone[{patch}]")
    for client in clients:
        cb = client.profile["clientbound"]["play"]
        expected = dispenser_slots(client)
        for packet, fields in play_packets(client, deadline=time.monotonic() + 10):
            if packet != cb["container_set_slot"] or fields.vi() != windows[client]:
                continue
            fields.vi()
            slot = struct.unpack(">h", fields.take(2))[0]
            if slot in expected:
                assert fields.rest() == expected.pop(slot), ("dispense_behavior", client.name, slot)
            if not expected:
                break
        assert not expected, ("missing item patch", client.name, expected)

        client.send(client.profile["serverbound"]["play"]["container_close"], varint(windows[client]))
    flush_views(clients, b"playdone")
    print(f"JAVA_PLAYLIST_PASS clients={len(clients)} slot=6")



def setup(root, port, extra):
    settings = {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("networking.java", "enabled"): "true",
        ("networking.java", "address"): json.dumps(f"127.0.0.1:{port}"),
        ("networking.java", "online_mode"): "false",
        ("networking.java", "encryption"): "false",
        ("networking.java.authentication", "enabled"): "false",
        ("networking.java", "view_distance"): "2",
        ("networking.java", "simulation_distance"): "2",
        ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"', ("world", "spawn_mobs"): "false",
        ("update_checker", "enabled"): "false",
    }
    write_engine_settings(root / "server.properties", settings | extra)
    enable_fixture_modules(root, "all")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="native-java-") as temp:
        root = Path(temp)
        port = free_port()
        setup(root, port, {})
        clients = []
        log = root / "server.log"
        with running(args.server, root, log) as process:
            try:
                for known in (True, False):
                    for protocol in PROFILES:
                        client = NativeJava(port, protocol, known)
                        clients.append(client)
                        client.configure()
                        client.join(peers={peer.entity for peer in clients[:-1]})
                        print(f"PASS Java {client.version} known_core={known} registry, tags, commands, chunk")
                # Close and rejoin each identity without a login retry or a file-save delay.
                joined = len(clients)
                for prior in tuple(clients):
                    offset = log.stat().st_size
                    prior.socket.close()
                    wait(process, log, f"{prior.name} left the game", offset)
                    client = NativeJava(port, prior.protocol, prior.known)
                    clients.append(client)
                    client.configure()
                    client.join()
                    print(f"PASS Java {client.version} known_core={client.known} reconnect and pong")
                reconnected = clients[joined:]
                check_effects(process, reconnected)
                check_rules(process, log, next(c for c in reconnected if c.protocol == 779))
                position = check_fills(process, log, reconnected)
                check_jukebox(process, reconnected, position)
                check_beacon(process, log, reconnected, position)
                check_playlist(process, log, reconnected, position)
            finally:
                for client in clients:
                    client.socket.close()
        check_saved_playlist(args.server, root, port, position)


if __name__ == "__main__":
    main()
