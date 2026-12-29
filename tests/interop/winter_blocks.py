"""Exercise the winter block palette and Bedrock's separate water layer."""

import hashlib
from itertools import product
import json
from pathlib import Path
import struct

from prepare_flat import command, wait

ASSETS = Path(__file__).resolve().parents[2] / "assets"
# Bedrock network IDs for still water (liquid_depth=0) and air.
WATER, AIR = 1211861802, 3690217760


def variants(prop):
    if prop["type"] == "boolean":
        return ("true", "false")
    if prop["type"] == "int":
        return range(prop["min"], prop["max"] + 1)
    return prop["values"]


def winter_fixture():
    def read(path):
        return json.loads((ASSETS / path).read_bytes())

    states = read("bedrock/26_70.json")
    props = {p["hash_key"]: p for p in read("properties.json")}
    names = {n for n, spec in states.items() if spec.get("states")} - {"scaffolding", "repeater"}
    blocks = {b["name"]: b for b in read("blocks.json")["blocks"] if b["name"] in names}
    edits = []
    expected = hashlib.sha256()
    for name in sorted(names):
        keys = [props[k] for k in blocks[name].get("properties", ())]
        values = product(*(variants(prop) for prop in keys))
        for row, primary in zip(values, states[name]["states"], strict=True):
            state = {p["serialized_name"]: value for p, value in zip(keys, row, strict=True)}
            options = ",".join(f"{key}={value}" for key, value in state.items())
            edits.append(f"{name}[{options}]" if options else name)
            water = WATER if state.get("waterlogged") == "true" else AIR
            expected.update(struct.pack(">II", primary, water))
    if len(edits) != 2115:
        raise ValueError(f"unexpected winter palette size {len(edits)}")
    return edits, expected.hexdigest()


def place_winter_section(server, client, transcript, x, z, edits):
    # Strict placement preserves each requested shape independently of its
    # neighbours. These are wire fixtures, including normally unreachable states.
    command(server, "gamerule minecraft:random_tick_speed 0")
    for index, block in enumerate(edits):
        dx, dz, y = index % 16, index // 16 % 16, 96 + index // 256
        command(server, f"setblock {x+dx} {y} {z+dz} minecraft:{block} strict")
    wait(client, transcript, "WINTER_EDITS_READY", seconds=30)
