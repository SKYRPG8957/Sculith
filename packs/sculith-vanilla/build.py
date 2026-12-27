"""Build the server-side Sculith catalogue from the engine's registry inputs."""

import argparse
import json
from pathlib import Path

from gameplay import gameplay_modules


HERE = Path(__file__).resolve().parent
ASSETS = HERE.parents[1] / "assets"
OUTPUT = HERE / "sculith-vanilla.scpack"


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def trade_items(wandering):
    # Include both costs and the output, including shared smith offers.
    items = set()
    root = ASSETS / "datapack/data/minecraft/villager_trade"
    if not root.is_dir():
        raise SystemExit("Build sculith-data first to populate the local registry inputs")
    for path in sorted(root.rglob("*.json")):
        if (path.relative_to(root).parts[0] == "wandering_trader") != wandering:
            continue
        trade = read(path)
        for field in ("wants", "wants_b", "gives"):
            if field in trade:
                items.add(trade[field]["id"].removeprefix("minecraft:"))
    if not items:
        raise SystemExit("Missing trade inputs")
    if not wandering:
        items.update(("enchanted_book", "filled_map", "potion", "suspicious_stew"))
    return sorted(items)


def catalogue():
    items = sorted(read(ASSETS / "items.json"))
    entities = sorted(read(ASSETS / "entities.json"))
    modules = [
        dict(id="pigs", entities=["pig"],
             items=["pig_spawn_egg", "porkchop", "cooked_porkchop"]),
        dict(id="cows", entities=["cow"],
             items=["cow_spawn_egg", "beef", "cooked_beef", "leather"]),
        dict(id="magma_cube", entities=["magma_cube"],
             items=["magma_cube_spawn_egg", "magma_cream"]),
        dict(id="villagers", entities=["villager"], items=["villager_spawn_egg"]),
        dict(id="villager_trading", requires=["villagers"],
             items=trade_items(False), features=["villager_trading"]),
        dict(id="wandering_trader", requires=["villager_trading"],
             entities=["wandering_trader", "trader_llama", "llama_spit"],
             items=sorted(set(trade_items(True)) |
                          {"wandering_trader_spawn_egg", "trader_llama_spawn_egg"})),
        dict(id="snowballs", entities=["snowball"], items=["snowball"],
             features=["snowball_knockback"]),
        dict(id="undead_freezing", immune_to_freezing=["#undead"]),
        dict(id="spiders", entities=["spider", "cave_spider"],
             items=["spider_spawn_egg", "cave_spider_spawn_egg", "spider_eye"],
             immune_to_poison=["spider", "cave_spider"]),
        dict(id="parched", entities=["parched"], items=["parched_spawn_egg"],
             immune_to_weakness=["parched"]),
        dict(id="tridents", entities=["trident"], items=["trident"]),
        dict(id="ender_pearls", entities=["ender_pearl", "endermite"], items=["ender_pearl"]),
    ]
    modules.extend(gameplay_modules(items))
    for module in modules:
        for name, registry in (("entities", entities), ("items", items)):
            missing = set(module.get(name, ())).difference(registry)
            if missing:
                raise SystemExit(f"Unknown {name} in {module['id']}: {sorted(missing)}")
    return dict(id="sculith-vanilla", registry="26.3", modules=modules,
                entities=entities, items=items)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    result = "SCULITH-PACK/1\n" + json.dumps(catalogue(), indent=2) + "\n"
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != result:
            raise SystemExit(f"Rebuild {OUTPUT.name}")
    else:
        OUTPUT.write_text(result, encoding="utf-8", newline="\n")
