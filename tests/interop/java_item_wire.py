"""Check 27 Java item stacks sent by a temporary full-pack server.

Run: python3 tests/interop/java_item_wire.py /path/to/sculith

Golden stacks use the Mojang dedicated server registries for 26.3 and
26.4/26.4.1 (identical IDs for these cases). To reproduce the IDs, call
SharedConstants.tryDetectVersion(), Bootstrap.bootStrap(), then read getId
and getKey for ITEM, DATA_COMPONENT_TYPE, SOUND_EVENT, ENTITY_TYPE and BLOCK
in BuiltInRegistries. Do not derive expectations from the server's remaps.
"""
import argparse
from collections import deque
import json
from pathlib import Path
import struct
import tempfile
import time

from java_native import NativeJava, play_packets, setup
from prepare_flat import command, running
from shared_resources import free_port


PROTOCOLS = (779, 778, 777)
PATCH = 'components:{"minecraft:break_sound":"minecraft:entity.experience_orb.pickup"}'
APPLE = '{id:"minecraft:apple",count:2,' + PATCH + '}'
ARROW = '{id:"minecraft:arrow",count:1,' + PATCH + '}'

# Item, component, command value, 777 stack, 778/779 stack.
# Stacks start count/item, nested templates item/count. Direct holder sets
# encode size + 1, while sound holders use registry ID + 1 (pickup 622/450).
CASES = (
    ("diamond_sword", "break_sound", '"minecraft:entity.experience_orb.pickup"',
     "01 9a08 0100 53 ef04", "01 b108 0100 54 c303"),
    ("bundle", "bundle_contents", "[" + APPLE + "]",
     "01 8109 0100 34 01 ef07 02 0100 53 ef04",
     "01 9909 0100 35 01 8608 02 0100 54 c303"),
    ("crossbow", "charged_projectiles", "[" + ARROW + "]",
     "01 d30b 0100 33 01 f107 01 0100 53 ef04",
     "01 ed0b 0100 34 01 8808 01 0100 54 c303"),
    ("iron_pickaxe", "tool",
     '{rules:[{blocks:"minecraft:cactus",correct_for_drops:1b}],can_destroy_blocks_in_creative:0b}',
     "01 9708 0100 1c 01 02 c802 000101 3f800000 0100",
     "01 ae08 0100 1c 01 02 cc02 000101 3f800000 0100"),
    ("stick", "repairable", '{items:["minecraft:apple","minecraft:oak_planks"]}',
     "01 a408 0100 21 03 ef07 3f", "01 bb08 0100 21 03 8608 4b"),
    ("iron_helmet", "equippable",
     '{slot:"head",equip_sound:"minecraft:block.amethyst_block.break",'
     'allowed_entities:["minecraft:horse","minecraft:pig"],'
     'shearing_sound:"minecraft:block.bamboo_wood_door.close"}',
     "01 b808 0100 20 04 1e 000001 03 43 65 0101010000 8301",
     "01 cf08 0100 20 04 dc0c 000001 03 44 67 0101010000 58"),
    ("paper", "mob_visibility",
     '{targeting_entity_types:["minecraft:wolf","minecraft:player"],visibility:0.5f}',
     "01 f908 0100 57 03 9801 9f01 3f000000",
     "01 9109 0100 58 03 9a01 a101 3f000000"),
    ("stone", "can_break", '[{blocks:"minecraft:cactus",' + PATCH + '}]',
     "01 01 0100 0f 010102 c802 000001 53 ef04 00",
     "01 01 0100 0f 010102 cc02 000001 54 c303 00"),
    ("chest", "container", "[{slot:3,item:" + APPLE + "}]",
     "01 9403 0100 4d 04 000000 01 ef07 02 0100 53 ef04",
     "01 a003 0100 4e 04 000000 01 8608 02 0100 54 c303"),
)


def fixtures(protocol):
    for item, component, value, legacy, current in CASES:
        spec = f"minecraft:{item}[minecraft:{component}={value}]"
        yield component, spec, bytes.fromhex(legacy if protocol == 777 else current)


def read_update(client, target):
    cb = client.profile["clientbound"]["play"]
    seen = deque(maxlen=5)
    # play_packets also caps the read at 2048 packets and handles keep-alives.
    for packet, fields in play_packets(client, deadline=time.monotonic() + 5):
        if packet == cb["container_set_slot"]:
            if fields.vi() != 0:
                continue
            fields.vi()  # state ID
            slot, = struct.unpack(">h", fields.take(2))
        elif packet == cb["set_player_inventory"]:
            index = fields.vi()
            if not 0 <= index < 9:
                continue
            slot = 36 + index
        else:
            continue
        size = len(fields.data) - fields.offset
        seen.append((packet, slot, size))
        if slot != target:
            continue
        if not 0 < size <= 256:
            raise AssertionError(("unexpected stack size", packet, slot, size))
        body = fields.rest()
        if body != b"\x00":
            return packet, body
    raise AssertionError(("missing hotbar update", target, list(seen)))


def check(process, port, protocol):
    client = NativeJava(port, protocol, True)
    try:
        client.configure()
        client.join()
        client.socket.settimeout(5)
        rows = []
        # A fresh player gets one distinct item in each hotbar slot.
        for slot, (name, spec, expected) in enumerate(fixtures(protocol), start=36):
            command(process, f"give {client.name} {spec} 1")
            try:
                packet, received = read_update(client, slot)
            except (AssertionError, OSError, EOFError) as exc:
                raise AssertionError((protocol, spec, slot, expected.hex(), str(exc))) from exc
            row = dict(protocol=protocol, name=name, packet=packet, slot=slot,
                       expected=expected.hex(), received=received.hex(), passed=received == expected)
            print(json.dumps(row, sort_keys=True), flush=True)
            rows.append(row)
        return rows
    finally:
        client.socket.close()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    if not __debug__:
        cli.error("Java client checks require Python without -O")
    rows = []
    with tempfile.TemporaryDirectory(prefix="java-item-wire-") as tmp:
        root = Path(tmp)
        port = free_port()
        setup(root, port, {("logging", "color"): "false"})
        with running(args.server.resolve(strict=True), root, root / "server.log") as process:
            for protocol in PROTOCOLS:
                rows.extend(check(process, port, protocol))
    bad = [(r["protocol"], r["name"]) for r in rows if not r["passed"]]
    print(json.dumps({"total": len(rows), "failed": bad, "passed": len(rows) - len(bad)}))
    return int(bool(bad) or len(rows) != 27)


if __name__ == "__main__":
    raise SystemExit(main())
