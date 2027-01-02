"""Check native Java Ice Caves registration, generated terrain and /fillbiome resends."""
import argparse
from contextlib import ExitStack
from pathlib import Path
import select
import struct
import tempfile
import time

from java_native import NativeJava, flush_views, setup
from java_profiles import PROFILES
from prepare_flat import command, running, wait
from shared_resources import Fields, free_port, read_nbt

# Paper 26.4.1, Overworld seed 0, noise biome at quart (1120, -2, -208).
X, Y, Z = 4480, -8, -832
COLUMN = X // 16, Z // 16
BIOMES = "minecraft:worldgen/biome"
ICE = "minecraft:ice_caves"
FROZEN = "minecraft:frozen_ocean"
ICE_TAGS = {
    "generated_in_below_zero_retrogen", "has_structure/mineshaft",
    "has_structure/ruined_portal_standard", "has_structure/stronghold",
    "has_structure/trial_chambers", "is_cave", "is_overworld",
    "spawns_cold_variant_farm_animals", "spawns_cold_variant_frogs",
    "spawns_cold_variants_underground", "spawns_snow_foxes",
    "spawns_white_rabbits", "stronghold_biased_to",
}


def registry_names(fields):
    names = []
    for _ in range(fields.vi()):
        names.append(fields.text())
        if fields.take(1) == b"\x01":
            read_nbt(fields)
    assert not fields.rest() and len(set(names)) == len(names)
    assert (names[23], names[27], names[66]) == (
        FROZEN, "minecraft:ice_spikes", "minecraft:wooded_badlands"
    )
    return names


def check_biome_tags(fields, names, current):
    tags = {}
    for _ in range(fields.vi()):
        registry = fields.text()
        for _ in range(fields.vi()):
            tag = fields.text()
            ids = [fields.vi() for _ in range(fields.vi())]
            if registry == BIOMES and tag.startswith("minecraft:"):
                tags[tag.removeprefix("minecraft:")] = [names[i] for i in ids]
    assert not fields.rest()
    assert FROZEN in tags["is_overworld"]
    memberships = {tag for tag, members in tags.items() if ICE in members}
    assert memberships == (ICE_TAGS if current else set()), memberships
    if current:
        assert tags["spawns_cold_variants_underground"] == [ICE]
        assert tags["is_cave"] == [
            "minecraft:lush_caves", "minecraft:deep_dark", "minecraft:dripstone_caves",
            "minecraft:sulfur_caves", ICE,
        ]
    else:
        assert "spawns_cold_variants_underground" not in tags


def skip_blocks(fields):
    bits = fields.take(1)[0]
    if not bits:
        fields.vi()
        return
    assert 4 <= bits <= 16, bits
    if bits <= 8:
        count = fields.vi()
        assert 2 <= count <= 1 << bits
        for _ in range(count):
            fields.vi()
    per_word = 64 // bits
    fields.take(8 * ((4096 + per_word - 1) // per_word))


def biome_section(fields, names, block_biomes):
    # 26.4 stores the displayed biome for every block in a level section.
    # The 4x4x4 noise grid remains the wire format on 26.3.
    volume = 4096 if block_biomes else 64
    bits = fields.take(1)[0]
    if not bits:
        return 0, (names[fields.vi()],) * volume
    if bits <= (8 if block_biomes else 3):
        count = fields.vi()
        assert 2 <= count <= 1 << bits
        palette = [names[fields.vi()] for _ in range(count)]
        assert len(set(palette)) == count, ("duplicate biome", palette)
    else:
        assert bits == (len(names) - 1).bit_length(), ("direct biome width", bits, len(names))
        palette = names
    # Java packs low bits first within each big-endian long. Values never straddle words.
    cells = []
    while len(cells) < volume:
        word, = struct.unpack(">Q", fields.take(8))
        for _ in range(min(64 // bits, volume - len(cells))):
            cells.append(palette[word & ((1 << bits) - 1)])
            word >>= bits
        assert word == 0, ("nonzero biome padding", bits, word)
    return bits, tuple(cells)


def column(fields, names, block_biomes, *, biomes_only=False):
    if not biomes_only:
        for _ in range(fields.vi()):
            fields.vi()  # heightmap type
            fields.take(8 * fields.vi())
    length = fields.vi()
    if biomes_only:
        assert 0 < length <= 2 * 1024 * 1024, ("biome column length", length)
    sections = Fields(fields.take(length))
    result = {}
    for y in range(-64, 320, 16):
        if not biomes_only:
            sections.take(4)  # non-air and liquid block counts
            skip_blocks(sections)
        result[y] = biome_section(sections, names, block_biomes)
    assert not sections.rest(), "wrong section length"
    return result


class IceViewer(NativeJava):
    configuring = False

    def configure(self, offer=None):
        self.configuring = True
        self.biomes = []
        self.samples = []
        self.updates = []
        super().configure(offer)
        self.configuring = False
        assert len(self.biomes) == 67 + int(self.current), self.biomes
        if self.current:
            assert self.biomes[67] == ICE

    def receive(self):
        packet, fields = super().receive()
        if self.configuring:
            cb = self.profile["clientbound"]["config"]
            data = Fields(fields.data[fields.offset:])
            if packet == cb["registry_data"] and data.text() == BIOMES:
                self.biomes = registry_names(data)
            elif packet == cb["update_tags"]:
                check_biome_tags(data, self.biomes, self.current)
        return packet, fields

    def handle_view(self, packet, fields):
        cb = self.profile["clientbound"]["play"]
        if packet == cb["chunks_biomes"]:
            # Each edit here targets one column. ChunkPos has Z in its high half.
            assert fields.vi() == 1, ("biome column count", self.name)
            z, x = struct.unpack(">ii", fields.take(8))
            assert (x, z) == COLUMN, ("biome column", self.name, x, z)
            self.updates.append(column(fields, self.biomes, self.current, biomes_only=True))
            assert not fields.rest(), ("trailing biome data", self.name)
            return True
        if packet == cb["level_chunk_with_light"]:
            data = Fields(fields.data[fields.offset:])
            if struct.unpack(">ii", data.take(8)) == COLUMN:
                self.samples.append(column(data, self.biomes, self.current))
        return super().handle_view(packet, fields)


def viewers(process, port, stack, known):
    clients = []
    for protocol in PROFILES:
        client = IceViewer(port, protocol, known)
        stack.callback(client.socket.close)
        client.configure()
        client.join()
        clients.append(client)
    command(process, "gamemode creative @a")
    for client in clients:
        command(process, f"tp {client.name} {X + 8.5} 128 {Z + 8.5}")
    streams = {c.socket: c for c in clients}
    deadline = time.monotonic() + 90
    while not all(c.center == COLUMN and c.samples for c in clients):
        if time.monotonic() >= deadline:
            raise TimeoutError([(c.name, c.center, len(c.samples)) for c in clients])
        for stream in select.select(list(streams), [], [], 0.5)[0]:
            client = streams[stream]
            packet, fields = client.receive()
            if packet == client.profile["clientbound"]["play"]["disconnect"]:
                raise AssertionError((client.name, read_nbt(fields)))
            client.handle_view(packet, fields)
    flush_views(clients, b"iceviews")
    return clients


def check_column(client, sample, expected):
    for y, source in expected.items():
        bits, cells = sample[y]
        if client.current:
            wanted = tuple(source)
        else:
            # The old edition samples the low corner of each 4³ cell.
            corners = (source[y0 * 256 + z * 16 + x]
                       for y0 in range(0, 16, 4) for z in range(0, 16, 4) for x in range(0, 16, 4))
            wanted = tuple(FROZEN if name == ICE else name for name in corners)
        if cells != wanted:
            i = next(i for i in range(len(wanted)) if cells[i] != wanted[i])
            side, stride = (16, 1) if client.current else (4, 4)
            position = X + stride * (i % side), y + stride * (i // (side * side)), Z + stride * ((i // side) % side)
            raise AssertionError((client.name, position, cells[i], wanted[i]))
        distinct = len(set(wanted))
        threshold = 256 if client.current else 8
        width = ((distinct - 1).bit_length() if distinct <= threshold
                 else (len(client.biomes) - 1).bit_length())
        assert bits == width, (client.name, y, bits, width)


def edit(process, log, clients, expected, start, end, biome):
    x, y, z = start
    count = 0
    for by in range(y, end[1] + 1):
        layer = expected[by // 16 * 16]
        for bz in range(z, end[2] + 1):
            for bx in range(x, end[0] + 1):
                index = (by % 16) * 256 + (bz - Z) * 16 + bx - X
                if layer[index] != biome:
                    count += 1
                    layer[index] = biome
    previous = [(len(c.samples), len(c.updates)) for c in clients]
    coords = " ".join(map(str, (*start, *end)))
    offset = log.stat().st_size
    command(process, f"fillbiome {coords} {biome}")
    reply = f"{count} biome entry/entries set between" if count else "No biome entries were changed"
    wait(process, log, reply, offset, 15)
    # The console reply follows the resend. Fence each FIFO before the next edit.
    flush_views(clients, b"icepaint")
    for client, (terrain, updates) in zip(clients, previous):
        assert len(client.samples) == terrain, ("full column resend", client.name, coords)
        assert len(client.updates) == updates + int(count > 0), (client.name, coords, updates, len(client.updates))
        if count:
            check_column(client, client.updates[-1], expected)


def check(process, log, port, stack):
    live = viewers(process, port, stack, False)
    reference = next(c for c in live if c.protocol == 779).samples[0]
    expected = {y: list(cells) for y, (_, cells) in reference.items()}
    natural = expected[Y // 16 * 16][Y % 16 * 256]
    assert natural == ICE, ("seed 0", X, Y, Z, natural)
    for client in live:
        check_column(client, client.samples[0], expected)

    # Keep the natural sample and make three independent palettes above it.
    before = {c.protocol: len(c.updates) for c in live}
    edit(process, log, live, expected, (X, 144, Z), (X + 15, 191, Z + 15), ICE)

    def cell(base, index, biome):
        x = X + index % 4 * 4
        y = base + index // 16 * 4
        z = Z + (index // 4) % 4 * 4
        edit(process, log, live, expected, (x, y, z), (x + 3, y + 3, z + 3), biome)

    cell(160, 1, FROZEN)  # Collapses to one entry on 777.
    cell(160, 2, "minecraft:plains")
    for i, name in enumerate(("badlands", "beach", "cherry_grove", "desert",
                              "forest", "ice_spikes", "jungle", "wooded_badlands")):
        cell(176, i * 9, "minecraft:" + name)
    # A non-corner edit must survive even when every quart sample is unchanged.
    spot = X + 5, 148, Z + 3
    for _ in range(2):
        edit(process, log, live, expected, spot, spot, "minecraft:swamp")
    # Cross a vertical section edge with unaligned X, Z and Y limits.
    edit(process, log, live, expected, (X + 5, 159, Z + 3), (X + 11, 161, Z + 13), "minecraft:mangrove_swamp")
    edit(process, log, live, expected, (X + 7, 181, Z + 1), (X + 7, 181, Z + 1), "minecraft:river")
    resends = {c.protocol: len(c.updates) - before[c.protocol] for c in live}
    # A fresh login gets the edited column through normal terrain delivery.
    late = viewers(process, port, stack, True)
    for client in late:
        check_column(client, client.samples[0], expected)
        widths = ",".join(str(client.samples[0][y][0]) for y in (144, 160, 176))
        name = ICE if client.current else FROZEN
        print(f"PASS ICE_CAVES_JAVA protocol={client.protocol} seed=0 biome={name} "
              f"id={client.biomes.index(name)} widths={widths} "
              f"resends={resends[client.protocol]} late_join=true", flush=True)

    return expected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ice-caves-java-") as temp:
        root, port = Path(temp), free_port()
        setup(root, port, {
            ("world", "generator"): '"normal"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as config:
            config.write("level-seed=0\nspawn-protection=0\ngenerate-structures=true\n")
        log = root / "server.log"
        with running(args.server, root, log) as process, ExitStack() as stack:
            expected = check(process, log, port, stack)
        with running(args.server, root, root / "restart.log") as process, ExitStack() as stack:
            for client in viewers(process, port, stack, False):
                check_column(client, client.samples[0], expected)
                print(f"PASS BLOCK_BIOMES_JAVA protocol={client.protocol} restart=true", flush=True)


if __name__ == "__main__":
    main()
