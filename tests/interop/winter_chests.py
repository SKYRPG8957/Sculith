"""Check seeded igloo and ancient city inventories against Paper 26.4.1 build 93."""
import argparse
from contextlib import closing
from pathlib import Path
import tempfile

from explorer_maps import Cartographer
from full_pack_encounters import NAME
from java_native import setup
from prepare_flat import command, running
from shared_resources import free_port

# Observed Java 779 container slots, including stack splits. In the igloo
# the disc rolls on either side of 0.30. The city seeds hit each ticket
# of the new weight-3 entry, and exercise both books and potions.
CASES = {
    ("igloo_chest", 1450): {
        "golden_apple": {6: 1}, "gold_nugget": {7: 1, 8: 2},
        "rotten_flesh": {17: 1}, "music_disc_flurry": {23: 1},
    },
    ("igloo_chest", 851): {
        "coal": {1: 1, 12: 1, 13: 1, 20: 2}, "golden_apple": {16: 1},
        "gold_nugget": {22: 1, 23: 1},
    },
    ("ancient_city", 83): {
        "enchanted_book": {1: 1}, "chiseled_soulshale": {2: 1},
        "bone": {3: 1, 20: 1, 24: 1}, "experience_bottle": {4: 1, 26: 1},
        "music_disc_13": {5: 1}, "sculk_sensor": {7: 1, 14: 1, 18: 1},
        "enchanted_golden_apple": {8: 1, 16: 1}, "glow_berries": {9: 1, 13: 1, 21: 1},
    },
    ("ancient_city", 26): {
        "bone": {1: 1, 5: 3, 11: 3, 12: 2, 15: 1, 18: 1, 21: 4, 22: 1, 24: 2},
        "coal": {7: 2, 25: 11}, "potion": {8: 1, 14: 1, 19: 1},
        "chiseled_soulshale": {17: 1},
    },
    ("ancient_city", 55): {
        "coal": {0: 6, 2: 2, 8: 2, 14: 1}, "amethyst_shard": {1: 4, 22: 1},
        "experience_bottle": {3: 1, 25: 1}, "chiseled_soulshale": {11: 1},
        "compass": {12: 1}, "glow_berries": {24: 1},
    },
}
PATCHES = {"enchanted_book": {"stored_enchantments": [(17, 1)]}, "potion": {"potion_contents": 33}}


def expected_slots(groups):
    result = {}
    for item, stacks in groups.items():
        for index, count in stacks.items():
            assert 0 <= index < 27 and index not in result
            result[index] = (item, count, PATCHES.get(item, {}))
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="winter-chests-") as directory:
        root = Path(directory)
        port = free_port()
        setup(root, port, {("logging", "color"): "false"})
        log = root / "server.log"
        with running(args.server, root, log) as process, closing(Cartographer(port, process, log)) as viewer:
            command(process, f"gamemode creative {NAME}")
            viewer.teleport("overworld", 8.5, 102, 8.5)
            viewer.ready("overworld", 8, 100, 8)
            viewer.query("fill 0 99 0 15 99 15 minecraft:stone", "Successfully filled")
            for sequence, ((table, seed), groups) in enumerate(CASES.items(), 1):
                x = 2 + 2 * sequence
                at = f"{x} 100 8"
                viewer.query(f"setblock {at} minecraft:chest", "Changed|placed|Set|block at|Block changed")
                tag = f'{{LootTable:"minecraft:chests/{table}",LootTableSeed:{seed}L}}'
                viewer.query(f"data merge block {at} {tag}", "Modified.*block")
                viewer.open_chest(x, 100, 8, None, sequence, expected_slots(groups))
                viewer.close_chest()
                print(f"Verified all 27 slots of {table} for seed {seed}")


if __name__ == "__main__":
    main()
