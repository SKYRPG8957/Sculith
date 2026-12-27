"""Resolve optional gameplay groups against the local server data during packaging."""

from functools import cache
import json
from pathlib import Path


DATA = Path(__file__).resolve().parents[2] / "assets/datapack/data/minecraft"


def key(name):
    return name.removeprefix("minecraft:")


def source(folder, name):
    return json.loads((DATA / folder / (name + ".json")).read_text(encoding="utf-8"))


@cache
def tag(name):
    items = set()
    for value in source("tags/item", name)["values"]:
        if value.startswith("#"):
            items.update(tag(key(value[1:])))
        else:
            items.add(key(value))
    return frozenset(items)


@cache
def drops(table):
    """Follow sub-tables and item tags, including all wool colors and fish rolls."""
    result = set()
    pending = [source("loot_table", table)]
    while pending:
        node = pending.pop()
        if isinstance(node, list):
            pending.extend(node)
        elif isinstance(node, dict):
            kind = node.get("type")
            if kind == "minecraft:item":
                name = key(node["name"])
                result.add(name)
                # A successful enchantment converts a book before the content
                # filter sees it. Keep either outcome in the selected module.
                modifiers = node.get("modifier", node.get("functions", []))
                if isinstance(modifiers, dict):
                    modifiers = [modifiers]
                if name == "book" and any(
                    key(f.get("type", f.get("function", ""))) in
                    {"enchant_with_levels", "enchant_randomly", "set_enchantments"}
                    for f in modifiers
                ):
                    result.add("enchanted_book")
            elif kind == "minecraft:tag":
                result.update(tag(key(node["items"].removeprefix("#"))))
            # Named tables need a lookup. Inline tables are visited below.
            elif kind == "minecraft:loot_table" and isinstance(node["value"], str):
                result.update(drops(key(node["value"])))
            pending.extend(node.values())
    return frozenset(result)


# Entity templates, transformations and projectiles that the actor creates.
# Spawn eggs remain opt-in for the associated types.
COMPANIONS = {
    "blaze": ["small_fireball"],
    "breeze": ["breeze_wind_charge", "wind_charge"],
    "camel_husk": ["parched"],
    "axolotl": ["tropical_fish"],
    "chicken": ["egg"],
    "creeper": ["area_effect_cloud"],
    "drowned": ["trident"],
    "ender_dragon": ["dragon_fireball", "area_effect_cloud", "end_crystal"],
    "enderman": ["ender_pearl", "endermite"],
    "evoker": ["evoker_fangs", "vex"],
    "frostbite": ["ice_ball"],
    "skeleton_horse": ["lightning_bolt", "skeleton"],
    "ghast": ["fireball"],
    "hoglin": ["zoglin"],
    "husk": ["zombie", "drowned"],
    "llama": ["llama_spit"],
    "mooshroom": ["cow"],
    "piglin": ["zombified_piglin"],
    "piglin_brute": ["zombified_piglin"],
    "pillager": ["firework_rocket"],
    "shulker": ["shulker_bullet"],
    "skeleton": ["stray"],
    "frog": ["tadpole"],
    "snow_golem": ["snowball"],
    "tadpole": ["frog"],
    "trader_llama": ["llama_spit"],
    "witch": ["splash_potion"],
    "zombie_villager": ["villager", "splash_potion"],
    "wither": ["wither_skull"],
    "zombie": ["drowned", "zombie_villager"],
}

TOOLS = {
    "allay": "amethyst_shard jukebox note_block music_disc_cat",
    "armadillo": "brush armadillo_scute wolf_armor",
    "bee": ("bee_nest beehive honeycomb honeycomb_block honey_bottle honey_block "
            "glass_bottle shears campfire soul_campfire sugar"),
    "bogged": "shears red_mushroom brown_mushroom tipped_arrow",
    "breeze": "breeze_rod wind_charge",
    "camel": "saddle",
    "camel_husk": "saddle",
    "cat": "cod salmon",
    "chicken": "egg brown_egg blue_egg",
    "copper_golem": "copper_block copper_chest carved_pumpkin honeycomb",
    "cow": "bucket milk_bucket",
    "creaking": "creaking_heart pale_oak_log resin_clump",
    "creeper": ("flint_and_steel fire_charge creeper_head zombie_head skeleton_skull "
                "wither_skeleton_skull piglin_head"),
    "donkey": "saddle chest",
    "drowned": "trident nautilus_shell",
    "ender_dragon": "end_crystal dragon_egg glass_bottle dragon_breath",
    "fox": "sweet_berries glow_berries",
    "frog": "frogspawn ochre_froglight pearlescent_froglight verdant_froglight",
    "goat": "goat_horn bucket milk_bucket",
    "horse": "saddle",
    "iron_golem": "iron_block carved_pumpkin",
    "llama": "chest",
    "mooshroom": "wheat shears bucket milk_bucket bowl mushroom_stew suspicious_stew red_mushroom brown_mushroom",
    "mule": "saddle chest",
    "nautilus": "saddle",
    "parrot": "wheat_seeds jukebox music_disc_cat",
    "pig": "saddle carrot_on_a_stick",
    "piglin": "crossbow golden_sword gold_ingot",
    "pillager": "crossbow firework_rocket",
    "sheep": "shears",
    "skeleton_horse": "saddle",
    "sniffer": "sniffer_egg torchflower_seeds pitcher_pod",
    "snow_golem": "snowball snow_block carved_pumpkin shears",
    "strider": "saddle warped_fungus_on_a_stick",
    "trader_llama": "chest",
    "turtle": "turtle_egg turtle_scute",
    "witch": "potion splash_potion glass_bottle",
    "wither": "soul_sand soul_soil wither_skeleton_skull nether_star beacon glass obsidian",
    "wolf": "bone wolf_armor armadillo_scute shears",
    "zombie_horse": "saddle",
    "zombie_nautilus": "saddle",
    "zombie_villager": "golden_apple splash_potion",
}

ACTIVITY = {
    "armadillo": "armadillo_shed",
    "cat": "cat_morning_gift",
    "chicken": "chicken_lay",
    "panda": "panda_sneeze",
    "piglin": "piglin_bartering",
    "sniffer": "sniffer_digging",
    "turtle": "turtle_grow",
}

# Keep contexts such as village trade offers explicitly selectable.
REQUIRES = {
    "wandering_trader": ["wandering_trader"],
    "drowned": ["tridents"],
    "enderman": ["ender_pearls"],
    "snow_golem": ["snowballs"],
}


def mob_module(name, items, cooked):
    # 26.4 supplements the bundled 26.3 tables in sculith-codegen.
    loot = {"rotten_flesh", "ice_ball"} if name == "frostbite" else drops("entities/" + name)
    available = set(loot) | {name + "_spawn_egg"}
    available.update(cooked[i] for i in loot if i in cooked)
    available.update(TOOLS.get(name, "").split())
    if name in {"iron_golem", "snow_golem", "copper_golem"}:
        available.update({"pumpkin", "jack_o_lantern", "shears"})
    if name == "warden":
        available.update({"sculk_shrieker", "sculk_sensor", "sculk_vein", "sculk",
                          "calibrated_sculk_sensor", "white_wool", "stone_hoe"})
    if name == "tadpole":
        available.add("slime_ball")
    if name == "copper_golem":
        available.update(i for i in items if i.endswith(("copper_golem_statue", "copper_chest")))
        available.update({
            "exposed_copper", "weathered_copper", "oxidized_copper", "waxed_copper_block",
            "waxed_exposed_copper", "waxed_weathered_copper", "waxed_oxidized_copper",
            "chest", "trapped_chest", "poppy",
        })
        available.update(tag("axes"))
    if name in ACTIVITY:
        available.update(drops("gameplay/" + ACTIVITY[name]))
    for suffix in ("_food", "_tempt_items", "_bucket_food"):
        food = name + suffix
        if (DATA / "tags/item" / (food + ".json")).is_file():
            available.update(tag(food))
    if name in {"donkey", "mule"}:
        available.update(tag("horse_food"))
    if name in {"cat", "wolf", "sheep"}:
        available.update(tag("dyes"))
    if name in {"llama", "trader_llama"}:
        available.update(tag("wool_carpets") | tag("llama_food"))
    if name == "happy_ghast":
        available.update(tag("harnesses"))
    if name in {"horse", "nautilus", "zombie_nautilus"}:
        suffix = "_horse_armor" if name == "horse" else "_nautilus_armor"
        available.update(item for item in items if item.endswith(suffix))
    if name + "_bucket" in items:
        available.update(("bucket", "water_bucket", name + "_bucket"))
    module = dict(id="mob_" + name, entities=sorted({name, *COMPANIONS.get(name, ())}),
                  items=sorted(available))
    if name in REQUIRES:
        module["requires"] = REQUIRES[name]
    if name in {"spider", "cave_spider"}:
        module["immune_to_poison"] = [name]
    if name == "parched":
        module["immune_to_weakness"] = [name]
    return module


def trial_items():
    # Include rewards, ominous projectiles, equipment, dispensers and supply rooms.
    tables = DATA / "loot_table"
    items = {"trial_spawner", "vault", "heavy_core", "mace", "experience_bottle",
             "enchanted_book", "ominous_bottle", "trial_key", "ominous_trial_key"}
    for file in tables.rglob("*.json"):
        table = file.relative_to(tables).with_suffix("").as_posix()
        if "trial_chamber" in table:
            items.update(drops(table))
    return sorted(items)


def machinery(items):
    parts = set("""
        redstone redstone_block redstone_torch repeater comparator target lever
        stone_pressure_plate polished_blackstone_pressure_plate light_weighted_pressure_plate
        heavy_weighted_pressure_plate daylight_detector hopper crafter dispenser dropper
        piston sticky_piston slime_block slime_ball honey_block observer redstone_lamp
        tripwire_hook string chest trapped_chest barrel furnace smoker blast_furnace
        note_block jukebox lectern chiseled_bookshelf decorated_pot composter
        lightning_rod copper_bulb sculk_sensor calibrated_sculk_sensor
        iron_door iron_trapdoor iron_ingot iron_nugget gold_ingot copper_ingot
        quartz glowstone glowstone_dust cobblestone stone smooth_stone stone_slab
        oak_planks crafting_table stick glass paper book writable_book
        water_bucket lava_bucket bucket cauldron
    """.split())
    parts.update(tag("buttons") | tag("wooden_pressure_plates") | tag("rails"))
    parts.update(i for i in items if i.endswith(("_copper_bulb", "_lightning_rod")))
    return sorted(parts)


def smithing_items(items):
    available = tag("trim_materials") | tag("trimmable_armor") | {
        "smithing_table", "netherite_ingot", "netherite_upgrade_smithing_template",
        "ancient_debris", "netherite_scrap", "diamond", "netherrack", "gold_ingot",
    }
    active = set(available)
    active.update(name for name in items if name.endswith("_armor_trim_smithing_template"))
    for path in sorted((DATA / "recipe").glob("netherite_*.json")):
        recipe = source("recipe", path.stem)
        if recipe["type"] == "minecraft:smithing_transform":
            active.update((key(recipe["base"]), key(recipe["result"]["id"])))
    return sorted(active)


def gameplay_modules(items):
    cooked = {}
    for file in (DATA / "recipe").glob("cooked_*.json"):
        recipe = source("recipe", file.stem)
        if recipe["type"] == "minecraft:smelting":
            cooked[key(recipe["ingredient"])] = key(recipe["result"]["id"])
    for item in items:
        if item.endswith("_spawn_egg"):
            yield mob_module(item.removesuffix("_spawn_egg"), items, cooked)
    yield dict(id="mob_giant", entities=["giant"])
    yield dict(id="mob_illusioner", entities=["illusioner"])
    yield dict(id="livestock", entities=["leash_knot"],
               requires=["mob_chicken", "mob_cow", "mob_goat", "mob_mooshroom", "mob_pig", "mob_sheep"],
               items=["golden_dandelion", "lead", "oak_fence", "oak_fence_gate"])
    yield dict(id="guardians", requires=["mob_guardian", "mob_elder_guardian"])
    yield dict(id="farming", items=sorted(tag("small_flowers") | tag("chicken_food") |
               tag("pig_food") | tag("cow_food") | {
                   "bone", "bone_meal", "sugar_cane", "cactus", "bamboo", "bamboo_block",
                   "farmland", "pumpkin", "melon", "melon_slice", "glistering_melon_slice",
                   "potato", "poisonous_potato", "baked_potato", "beetroot", "beetroot_soup",
                   "bowl", "sweet_berries", "glow_berries", "hay_block", "paper", "sugar",
                   "bucket", "water_bucket", "dispenser", "composter", "hopper", "sand",
                   "wooden_hoe", "stone_hoe", "iron_hoe", "cocoa_beans", "jungle_log",
                   "torchflower", "pitcher_plant", "shears", "moss_block", "kelp",
               }))
    excavation = {"brush", "copper_ingot", "stick", "feather", "sand", "gravel",
                  "suspicious_sand", "suspicious_gravel", "brick", "decorated_pot"}
    for table in sorted((DATA / "loot_table" / "archaeology").glob("*.json")):
        excavation.update(drops("archaeology/" + table.stem))
    maps = {item for item in items if item.endswith("_map")}
    yield dict(id="cartography", items=sorted(maps | {
        "map", "compass", "paper", "cartography_table", "glass_pane",
        "sugar_cane", "redstone", "iron_ingot",
    }))
    yield dict(id="smithing", items=smithing_items(items))
    yield dict(id="archaeology", items=sorted(excavation))
    yield dict(id="fishing", entities=["fishing_bobber"],
               items=sorted(drops("gameplay/fishing") | {"fishing_rod", "water_bucket", "bucket"}))
    for name, endings in (("boats", ("_boat", "_raft")), ("minecarts", ("minecart",))):
        vehicles = [item for item in items if item.endswith(endings)]
        supplies = ["rail", "powered_rail", "activator_rail", "detector_rail"] if name == "minecarts" else []
        actors = vehicles + (["spawner_minecart", "tnt"] if name == "minecarts" else [])
        yield dict(id=name, entities=actors, items=sorted(vehicles + supplies))
    yield dict(id="decorations", entities=["cushion", "painting", "item_frame", "glow_item_frame", "mannequin"],
               items=sorted([i for i in items if i.endswith("_cushion")] +
                            ["painting", "item_frame", "glow_item_frame", "glow_ink_sac", "leather"]))
    yield dict(id="archery", entities=["spectral_arrow", "firework_rocket"],
               items=["crossbow", "spectral_arrow", "tipped_arrow", "firework_rocket", "firework_star",
                      "paper", "gunpowder", "glowstone_dust", "tripwire_hook"])
    yield dict(id="explosives", entities=["tnt", "small_fireball"],
               items=["tnt", "flint_and_steel", "gunpowder", "sand", "fire_charge", "dispenser"])
    yield dict(id="redstone", items=machinery(items))
    yield dict(id="raids", requires=["villagers", "mob_pillager", "mob_vindicator",
               "mob_evoker", "mob_witch", "mob_ravager", "archery"],
               items=["ominous_bottle", "white_banner", "emerald", "bell", "white_bed",
                      "iron_axe", "totem_of_undying"])
    yield dict(id="trial_chambers", requires=["mob_breeze", "mob_bogged", "mob_husk",
               "mob_skeleton", "mob_stray", "mob_slime", "mob_silverfish", "spiders", "brewing",
               "tridents", "ender_pearls"], entities=["ominous_item_spawner", "experience_bottle",
               "small_fireball", "snowball", "egg"], items=trial_items())
    yield dict(id="end_portal", requires=["ender_pearls", "mob_ender_dragon"],
               entities=["eye_of_ender"], items=["ender_eye", "end_portal_frame", "blaze_powder",
                         "blaze_rod", "obsidian", "end_stone", "glass", "ghast_tear"])
    yield dict(id="end_cities", requires=["mob_shulker"],
               entities=["item_frame", "firework_rocket"],
               items=sorted(drops("chests/end_city_treasure") | tag("shulker_boxes") |
                            tag("dyes") | {"chest", "item_frame", "dragon_head", "elytra",
                            "firework_rocket", "firework_star", "paper", "gunpowder",
                            "end_rod", "chorus_flower", "chorus_fruit", "popped_chorus_fruit",
                            "purpur_block", "purpur_pillar", "purpur_stairs", "purpur_slab",
                            "end_stone", "end_stone_bricks", "phantom_membrane"}))
    yield dict(id="brewing", entities=["splash_potion", "lingering_potion", "area_effect_cloud"],
               items=sorted({"potion", "splash_potion", "lingering_potion", "tipped_arrow",
                             "brewing_stand", "glass_bottle", "cauldron", "water_bucket", "bucket",
                             "nether_wart", "soul_sand", "blaze_rod", "blaze_powder", "redstone",
                             "gunpowder", "glowstone_dust", "dragon_breath", "fermented_spider_eye",
                             "golden_carrot", "glistering_melon_slice", "magma_cream", "pufferfish",
                             "spider_eye", "sugar", "phantom_membrane", "turtle_helmet", "rabbit_foot",
                             "ghast_tear", "breeze_rod", "slime_block", "stone", "cobweb", "ice_ball"}))
    yield dict(id="winter", requires=["mob_frostbite", "brewing"],
               items=sorted({item for item in items if item.startswith((
                   "calcite_", "polished_calcite", "packed_ice_brick", "snow_brick", "chiseled_packed_ice",
               ))} | {"brittle_ice", "icicle", "ice_crystal", "music_disc_flurry", "chiseled_soulshale",
                     "calcite", "packed_ice", "snow_block", "soul_sand", "soul_soil",
                     "stonecutter", "jukebox"}))
