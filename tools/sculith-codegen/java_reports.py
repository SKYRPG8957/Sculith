"""Convert Java 26.4 server --reports to packet IDs and contiguous ID ranges."""

import argparse
import json
from pathlib import Path

ASSETS = Path(__file__).resolve().parents[2] / "assets"
OUTPUT = ASSETS / "java"
SOURCES = {
    "item": "items",
    "entity_type": "entities",
    "menu": "screens",
    "data_component_type": "data_component",
    "sound_event": "sounds",
    "particle_type": "particles",
    "fluid": "fluids",
}
RENAMED = {
    "fluid": {"flowing_water": "water", "flowing_lava": "lava"},
    "particle_type": {"item_snowball": "snowflake"},
}


def load(path):
    return json.loads(path.read_text(encoding="utf-8"))


def output(name, data):
    (OUTPUT / name).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def ordered_keys(source):
    if isinstance(source, dict):
        return {v["id"]: k.removeprefix("minecraft:") for k, v in source.items()}
    return {i: v if isinstance(v, str) else v["name"] for i, v in enumerate(source)}


def ranges(ids):
    # Inclusive first and last source IDs followed by the corresponding first wire ID.
    result = []
    for source in range(len(ids)):
        if result and ids[source] == ids[source - 1] + 1:
            result[-1][1] = source
        else:
            result.append([source, source, ids[source]])
    return result


def extra_sounds(registries):
    # A holder for a newer sound can be retained by its resource name even
    # when no matching stable plugin enum value exists.
    entries = registries["minecraft:sound_event"]["entries"]
    source = set(ordered_keys(load(ASSETS / "sounds.json")).values())
    sounds = {v["protocol_id"]: k for k, v in entries.items()}
    if sorted(sounds) != list(range(len(entries))):
        raise ValueError("Expected contiguous Java sound IDs")
    return {i: name for i, name in sorted(sounds.items()) if name.removeprefix("minecraft:") not in source}


def registry_ranges(reports, registries):
    blocks = load(reports / "blocks.json")
    mappings = {}
    for registry, file in SOURCES.items():
        entries = registries["minecraft:" + registry]["entries"]
        source = ordered_keys(load(ASSETS / (file + ".json")))
        aliases = RENAMED.get(registry, {})
        ids = {}
        for local, name in source.items():
            if registry == "sound_event" and name == "intentionally_empty":
                ids[local] = 65535  # Sent as a named, inline event.
                continue
            ids[local] = entries["minecraft:" + aliases.get(name, name)]["protocol_id"]
        mappings[registry] = ranges(ids)

    block_ids, states = {}, {}
    for block in load(ASSETS / "blocks.json")["blocks"]:
        key = "minecraft:" + block["name"]
        block_ids[block["id"]] = registries["minecraft:block"]["entries"][key]["protocol_id"]
        wire = blocks[key]["states"]
        if key == "minecraft:jukebox":
            wire = [s for s in wire if s["properties"]["playlist_mode"] == "false"]
        for local, remote in zip(block["states"], wire, strict=True):
            states[local["id"]] = remote["id"]
    mappings["block"] = ranges(block_ids)
    mappings["block_state"] = ranges(states)
    return mappings


def dispense_behaviors(reports, registries):
    # Stable item names let this table survive registry reordering.
    result = {}
    for key in sorted(registries["minecraft:item"]["entries"]):
        name = key.removeprefix("minecraft:")
        item = load(reports / "minecraft/components/item" / (name + ".json"))
        behavior = item["components"]["minecraft:dispense_behavior"].removeprefix("minecraft:")
        if behavior != "default":
            result[name] = behavior
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path, help="generated/reports from Java 26.4")
    reports = parser.parse_args().reports
    packets = load(reports / "packets.json")
    output_packets = {"version": 778}
    for direction in ("serverbound", "clientbound"):
        phases = {}
        for phase, directions in packets.items():
            if direction in directions:
                entries = sorted(directions[direction].items(), key=lambda pair: pair[1]["protocol_id"])
                phases[phase.replace("configuration", "config")] = {
                    name.removeprefix("minecraft:"): value["protocol_id"] for name, value in entries
                }
        output_packets[direction] = phases
    registries = load(reports / "registries.json")
    mappings = registry_ranges(reports, registries)
    OUTPUT.mkdir(exist_ok=True)
    output("26_4_packets.json", output_packets)
    output("26_4_extra_sounds.json", extra_sounds(registries))
    output("26_4_dispense_behaviors.json", dispense_behaviors(reports, registries))
    tables = []
    for registry, runs in mappings.items():
        rows = ",\n    ".join(json.dumps(run) for run in runs)
        tables.append(f'  "{registry}": [\n    {rows}\n  ]')
    (OUTPUT / "26_4_registries.json").write_text(
        "{\n" + ",\n".join(tables) + "\n}\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
