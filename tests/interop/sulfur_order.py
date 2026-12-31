"""Compare seed-zero Java 779 sulfur pools on repeated visits to fresh worlds."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import select
import struct
import tempfile
import time

from ice_caves_java import skip_blocks
from java_native import NativeJava, setup
from prepare_flat import command, running, wait
from shared_resources import Fields, ROOT, free_port, read_nbt
from terrain_reference.check import state_ids

CENTER = (-112, -32)
ROUTES = {
    "direct": (),
    "west": ((-118, -32),),
    "east": ((-106, -32),),
    "north": ((-112, -38),),
    "south": ((-112, -26),),
}
# Paper 26.4.1-94, first full columns with seed 0. The first two pools
# invalidate each other's rims. The last four cells also exercise ties in
# the outer rings, where stable coordinate order alone misses entire pools.
POINTS = (
    (-1762, 7, -479), (-1761, 7, -479), (-1765, 5, -474), (-1756, 4, -481),
    (-1803, -16, -470), (-1795, -46, -477), (-1812, 28, -522), (-1751, -23, -522),
)
HIGH = ("water", "sulfur", "potent_sulfur", "sulfur")
LOW = ("cinnabar", "cave_air", "cinnabar", "potent_sulfur")
RIM = ("potent_sulfur", "sulfur", "sulfur", "sulfur")
EXPECTED = {
    "direct": HIGH + RIM,
    "west": HIGH + ("sulfur", "potent_sulfur", "potent_sulfur", "sulfur"),
    "east": LOW + RIM,
    "north": LOW + ("potent_sulfur", "sulfur", "sulfur", "cinnabar"),
    "south": ("water", "water", "cinnabar", "sulfur") + RIM,
}


def square(x, z):
    return {(x + dx, z + dz) for dx in range(-2, 3) for dz in range(-2, 3)}


TARGET = square(*CENTER)


def block_names():
    blocks = json.loads((ROOT / "assets/blocks.json").read_bytes())["blocks"]
    names = {s["id"]: b["name"].removeprefix("minecraft:") for b in blocks for s in b["states"]}
    return {wire: names[state] for wire, state in state_ids().items()}


def container(fields, names=None):
    # Java 779 uses 4096 cells for both blocks and biomes. Skip biome values.
    bits = fields.take(1)[0]
    if not bits:
        index = fields.vi()
        return [names[index]] * 4096 if names is not None else None
    if names is None:
        assert 1 <= bits <= 8, bits
    else:
        assert 4 <= bits <= 8 or bits == 16, bits
    if bits <= 8:
        count = fields.vi()
        assert 1 <= count <= 1 << bits
        ids = [fields.vi() for _ in range(count)]
        if names is not None:
            names = [names[i] for i in ids]
    width = 64 // bits
    data = fields.take(8 * ((4096 + width - 1) // width))
    if names is not None:
        cells = []
        for word, in struct.iter_unpack(">Q", data):
            for _ in range(min(width, 4096 - len(cells))):
                cells.append(names[word & ((1 << bits) - 1)])
                word >>= bits
        return cells


def column(fields, names):
    for _ in range(fields.vi()):
        fields.vi()  # heightmap type
        fields.take(8 * fields.vi())
    sections = Fields(fields.take(fields.vi()))
    result = []
    for y in range(-64, 320, 16):
        sections.take(4)
        if -48 <= y < 32:
            result.extend(container(sections, names))
        else:
            skip_blocks(sections)
        container(sections)
    assert not sections.rest() and len(result) == 80 * 256
    return result


class Viewer(NativeJava):
    def __init__(self, port, names):
        super().__init__(port, 779, False)
        self.names = names
        self.samples = {}

    def handle_view(self, packet, fields):
        cb = self.profile["clientbound"]["play"]
        if packet == cb["forget_level_chunk"]:
            z, x = struct.unpack(">ii", fields.take(8))
            self.columns.discard((x, z))
            return True
        if packet == cb["level_chunk_with_light"]:
            pos = struct.unpack(">ii", fields.take(8))
            self.columns.add(pos)
            if pos in TARGET and pos not in self.samples:
                self.samples[pos] = column(fields, self.names)
            return True
        return super().handle_view(packet, fields)

    def visit(self, process, x, z):
        wanted = square(x, z)
        dest = (x * 16 + 8.5, 126, z * 16 + 8.5)
        command(process, f"tp {self.name} " + " ".join(map(str, dest)))
        deadline = time.monotonic() + 160
        while self.position != dest or wanted - self.columns:
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError((dest, self.position, sorted(wanted - self.columns)))
            if select.select([self.socket], [], [], 0.5)[0]:
                packet, fields = self.receive()
                if packet == self.profile["clientbound"]["play"]["disconnect"]:
                    raise AssertionError(("disconnect", read_nbt(fields)))
                self.handle_view(packet, fields)


def capture(server, route, names):
    with tempfile.TemporaryDirectory(prefix="sulfur-order-") as temp:
        root, port = Path(temp), free_port()
        setup(root, port, {
            ("world.chunk", "type"): '"anvil"',
            ("world", "generator"): '"normal"',
            ("networking.java", "view_distance"): "4",
            ("networking.lan_broadcast", "enabled"): "false",
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as config:
            config.write("level-seed=0\nspawn-protection=0\ngenerate-structures=true\n")
        log = root / "server.log"
        with running(server, root, log) as process:
            # A sulfur spike can grow between terrain generation and the
            # first chunk packet. Compare terrain before random block ticks.
            offset = log.stat().st_size
            command(process, "gamerule minecraft:random_tick_speed 0")
            wait(process, log, "Game rule random_tick_speed is now set to 0", offset, 10)
            viewer = Viewer(port, names)
            with closing(viewer.socket):
                viewer.configure()
                viewer.join()
                command(process, "gamemode creative @a")
                for waypoint in ROUTES[route]:
                    viewer.visit(process, *waypoint)
                assert not viewer.samples, ("premature target chunks", sorted(viewer.samples))
                viewer.visit(process, *CENTER)
                assert viewer.samples.keys() == TARGET
                return viewer.samples


def compare(first, current):
    count, example = 0, None
    for x, z in sorted(TARGET):
        old, new = first[x, z], current[x, z]
        if old == new:
            continue
        for i, (a, b) in enumerate(zip(old, new, strict=True)):
            if a != b:
                count += 1
                if example is None:
                    example = (16 * x + i % 16, i // 256 - 48, 16 * z + i // 16 % 16), a, b
    return count, example


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("--routes", nargs="+", choices=ROUTES, default=list(ROUTES))
    parser.add_argument("--repeat", type=int, default=2, help="fresh worlds per route")
    args = parser.parse_args()
    if args.repeat < 1:
        parser.error("--repeat must be positive")
    names = block_names()
    failures = []
    for route in args.routes:
        expected = EXPECTED[route]
        for run in range(1, args.repeat + 1):
            sample = capture(args.server, route, names)
            if run == 1:
                first = sample
            values = tuple(sample[x // 16, z // 16][(y + 48) * 256 + z % 16 * 16 + x % 16]
                           for x, y, z in POINTS)
            count, example = compare(first, sample)
            print(f"SULFUR_ORDER route={route} run={run} columns=25 blocks=512000 "
                  f"pools={values} changed={count if run > 1 else 'baseline'}", flush=True)
            if count:
                failures.append((route, run, count, "first difference", example))
            for pos, want, got in zip(POINTS, expected, values, strict=True):
                if want != got:
                    failures.append((route, run, pos, want, got))
    if failures:
        raise AssertionError(failures)
    print(f"PASS SULFUR_ORDER protocol=779 routes={args.routes} repeat={args.repeat}")


if __name__ == "__main__":
    main()
