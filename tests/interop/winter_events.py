"""Compare falling blocks and zombie conversions on two concurrent Bedrock connections."""
import argparse
from collections import Counter, defaultdict
from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory

from bedrock_pair import connect_pair, start_world
from prepare_flat import command, running, wait


# Signed VARIANT values observed on BDS 1.26.71.1. The first section of
# an icicle is attached while falling. All impacts use the detached tip.
SPIKES = {
    3: ("icicle", ((-2103199525,), (2011151050, -1905243028), (140166292, 1438070781, -1905243028))),
    7: ("pointed_dripstone", ((1659726445,), (-1354949280, 1659726445), (-1656947978, -1354949280, 1659726445))),
    11: ("sulfur_spike", ((-1334289858,), (-1613418373, -1334289858), (-2079568633, -1613418373, -1334289858))),
}
LANES = (
    ("zombie", "powder_snow", "convert_to_frostbite"),
    ("drowned", "powder_snow", "convert_to_zombie"),
    ("husk", "powder_snow", "mob.husk.convert_to_zombie"),
    ("frostbite", "water", "convert_to_zombie"),
    ("husk", "water", "mob.husk.convert_to_zombie"),
    ("zombie", "water", "convert_to_drowned"),
)


def exercise(server, log):
    def send(line):
        command(server, line)

    def advance(ticks):
        offset = log.stat().st_size
        send(f"tick sprint {ticks}t")
        wait(server, log, f"Tick sprint completed after {ticks} ticks", offset, 30)

    for line in ("gamemode creative @a", "tp @a 1 -59 1", "difficulty normal",
                 "time set midnight", "tick freeze"):
        send(line)
    wait(server, log, "The game is frozen", seconds=10)
    advance(7)
    send("fill 1 -60 1 18 -60 15 minecraft:stone")
    for x, (block, _) in SPIKES.items():
        for length in (1, 2, 3):
            z = 3 * length
            send(f"setblock {x} -52 {z} minecraft:stone")
            for n in range(length):
                shape = ("tip", "frustum", "base")[length - n - 1]
                attached = (",attached=true" if n == 0 else ",attached=false") if block == "icicle" else ""
                send(f"setblock {x} {-53 - n} {z} minecraft:{block}[vertical_direction=down,"
                     f"thickness={shape},waterlogged=false{attached}] strict")
    advance(5)
    for x in SPIKES:
        for z in (3, 6, 9):
            send(f"setblock {x} -52 {z} minecraft:air")
    advance(55)
    for z in (3, 9):
        for i, (kind, fluid, _) in enumerate(LANES):
            x = 2 + 3 * i
            send(f"fill {x - 1} -59 {z - 1} {x + 1} -56 {z + 1} minecraft:glass")
            send(f"fill {x} -59 {z} {x} -57 {z} minecraft:{fluid}")
            send(f"summon minecraft:{kind} {x}.5 -59 {z}.5 "
                 f"{{PersistenceRequired:1b,IsBaby:{int(z == 9)}b}}")
    # Two snow transformations fit in this window. Water converts once.
    for ticks in (174, 296, 178, 305, 15):
        advance(ticks)
    send("summon minecraft:iron_golem 3 -59 13 {NoAI:1b}")
    advance(5)


def verify(log, protocol):
    falls, impacts = defaultdict(list), defaultdict(list)
    sources, transformed, removed = {}, set(), set()
    heard = Counter()
    mask = (1 << 55) | (1 << 40)
    for line in log.read_text().splitlines():
        match line.split():
            case ["FALL", x, y, z, variant]:
                falls[float(x) - .5, float(z) - .5].append((float(y), int(variant)))
            case ["IMPACT", x, y, z, event, block]:
                assert float(y) == -59, line
                impacts[float(x), float(z)].append((int(event), int(block)))
            case ["MOB", actor, runtime, source, x, y, z]:
                sources[actor] = (runtime, source, float(x), float(y), float(z))
            case ["FLAGS", runtime, value] if int(value) & mask:
                assert int(value) & (mask | 1 << 12) == mask, line
                transformed.add(runtime)
            case ["REMOVE", actor]:
                removed.add(actor)
            case ["CONVERT", actor, kind, sound, baby, x, y, z, extra, global_, override]:
                runtime, source, sx, sy, sz = sources[actor]
                assert actor in removed and runtime in transformed and kind == source, (protocol, line)
                assert (float(x), float(z)) == (sx, sz) and baby == str(sz == 9.5).lower(), line
                assert abs(float(y) - sy - (.49 if baby == "true" else .95)) < .0001, line
                assert (extra, global_, override) == ("-1", "false", "false"), line
                heard[sx, sz, kind, sound] += 1

    assert len(falls) == len(impacts) == 9, (protocol, falls, impacts)
    for x in SPIKES:
        _, shapes = SPIKES[7 if x == 3 and protocol == 2225 else x]
        for length, variants in enumerate(shapes, 1):
            cell = x, length * 3
            assert tuple(v for _, v in sorted(falls[cell], reverse=True)) == variants, (protocol, cell, falls[cell])
            expected = [(2021, shapes[-1][-1]), (1064, shapes[-1][-1])] * length
            assert impacts[cell] == expected, (protocol, cell, impacts[cell])

    expected = Counter()
    for z in (3.5, 9.5):
        for i, (kind, _, sound) in enumerate(LANES):
            if protocol == 2259 or kind == "husk" or sound == "convert_to_drowned":
                expected[2.5 + 3 * i, z, "minecraft:" + kind, sound] += 1
            if protocol == 2259 and i in (1, 2):
                expected[2.5 + 3 * i, z, "minecraft:zombie", "convert_to_frostbite"] += 1
    assert heard == expected, (protocol, heard - expected, expected - heard)
    print(f"WINTER_EVENTS_PASS protocol={protocol} falls=18 impacts=18 sounds={heard.total()}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "legacy", "current"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O to check packet contents")
    with TemporaryDirectory(prefix="winter-events-") as tmp, ExitStack() as stack:
        root = Path(tmp)
        _, port = start_world(root)
        log = root / "server.log"
        server = stack.enter_context(running(args.server.resolve(strict=True), root, log))
        logs = []
        try:
            clients = connect_pair(root, port, [(2225, args.legacy), (2259, args.current)], stack, "winter-events", logs)
            for client, path, protocol in clients:
                wait(client, path, f"WINTER_READY {protocol}", seconds=20)
            exercise(server, log)
            for client, path, protocol in clients:
                if client.wait(timeout=15) or "WINTER_END" not in path.read_text():
                    raise RuntimeError(f"{protocol} disconnected before final marker")
                verify(path, protocol)
        except Exception:
            for path in logs:
                print(path.name, path.read_text(errors="replace")[-2000:], flush=True)
            raise


if __name__ == "__main__":
    main()
