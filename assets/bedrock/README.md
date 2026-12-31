# Bedrock Assets

This directory contains a number of different data files used to help support connecting via Bedrock Edition clients (including Java => Bedrock remapping).

- `packets.json`
    - Packet names and numeric IDs from [gophertunnel](https://github.com/Sandertv/gophertunnel/blob/e2251a60f71d/minecraft/protocol/packet/id.go), protocol 2225, including retained legacy IDs.
    - `sculith-codegen` generates the constants used by Bedrock packet definitions and the diagnostic name lookup. This catalogue does not indicate codec or gameplay coverage.
    - See `LICENSE-GOPHERTUNNEL` for the MIT license and copyright notice.

- `block_states.nbt`
    - converted from [CloudburstMC/Data's 26.60 dump](https://github.com/CloudburstMC/Data) `block_palette.nbt` into concatenated Bedrock network NBT; the same dump supplies `recipes.json.gz`, `jigsaw_structure_data.nbt`, and `voxel_shapes.json.gz`.
    - Provides a listing of all blocks and block states that exist in Bedrock. Used to build a mapping from Java block states to Bedrock ones by matching (string) identifiers and data components.
- `recipes.json.gz`
    - minified and gzip-compressed from [CloudburstMC/Data's 26.60 dump](https://github.com/CloudburstMC/Data) `recipes.json` (mined from BDS).
    - Validated and converted by `sculith-codegen` into the static `CCraftingData` wire sections and stonecutter lookup table.
- `jigsaw_structure_data.nbt`
    - downloaded from [CloudburstMC/Data's 26.60 dump](https://github.com/CloudburstMC/Data) `jigsaw_structure_data.nbt` (gzip-compressed BDS jigsaw rules, processors, structure sets, and template pools).
    - Validated and converted by `sculith-codegen` into the static `CJigsawStructureData` Bedrock network NBT payload.
- `voxel_shapes.json.gz`
    - minified and gzip-compressed from [CloudburstMC/Data's 26.60 dump](https://github.com/CloudburstMC/Data) `voxel_shapes.json` (mined from BDS).
    - Validated and converted by `sculith-codegen` into the static `CVoxelShapes` wire payload.
- `blocks.nbt`
    - downloaded from [GeyserMC/mappings for Java 26.3 and Bedrock 26.60](https://github.com/GeyserMC/mappings/blob/b4cec82d49fe75f222e1ad6dc0fd2a23ee89626c/blocks.nbt)
    - Defines the exact Bedrock block identifier and property mappings for every Java Edition block state ID. Used in code generation to translate Java block states to Bedrock counterparts.
- `item_components.nbt`
    - mined from BDS (file hosted at [CloudburstMC/Data](https://github.com/CloudburstMC/Data))
- `runtime_item_states.json`
    - mined from BDS (file hosted at [CloudburstMC/Data](https://github.com/CloudburstMC/Data))
- `item_data_overrides.json`
    - adapted from [GeyserMC/mappings](https://github.com/GeyserMC/mappings/blob/ba81ded46ea9920a206847e51e0a939fb3dbbdda/items.json) `items.json`.
    - Strips everything except the `bedrock_data` field (making it the value of each corresponding top-level key), omitting any `0` values.
    - Most of `items.json` is automatically generated, but that value appears to be manually maintained by the Geyser team. We separate that out for our own use, while keeping the rest generated.
- `biomes.json`
    - downloaded from [GeyserMC/mappings](https://github.com/GeyserMC/mappings/blob/ba81ded46ea9920a206847e51e0a939fb3dbbdda/biomes.json)
    - Maps Java Edition biome identifiers to their corresponding Bedrock Edition biome ID. Used in code generation to translate Java biomes to Bedrock counterparts.
    - Sculith also maps `minecraft:ice_caves` to 196, verified in Bedrock Dedicated Server 1.26.71.1 at (-2940, 5, 1953) in seed 0. Protocol 2225 receives the frozen ocean palette entry while the world retains the original biome.
- `biome_definitions.nbt`
    - downloaded from [Kaooot/bedrock-network-data](https://github.com/Kaooot/bedrock-network-data/blob/427acba7044a75fb9ee884ec347704927968098f/release/1.26.60/biome_definitions.nbt)
    - Contains the gzip-compressed vanilla biome registry extracted from Bedrock Dedicated Server 1.26.60 (unchanged through 1.26.63).
    - Validated and converted by `sculith-codegen` into the static `BiomeDefinitionList` wire payload used during Bedrock world initialization.
- `entity_identifiers.dat`
    - downloaded from [CloudburstMC/Data](https://github.com/CloudburstMC/Data/blob/8754b101680c9235fbf18e6c6072d5e35c5805ff/entity_identifiers.dat), alongside the 26.60 registry data above. The 26.70 snapshot below supplies the `minecraft:frostbite` entry (runtime ID 155).
    - Contains the vanilla `AvailableActorIdentifiers` network NBT. Shared models append their native identifiers to an immutable startup copy; vanilla runtime IDs are preserved.
- `livestock_geometry.json`
    - Base collision dimensions and baby scale observed in `AddActor` on Bedrock Dedicated Server 1.26.63.1 for chickens, cows, pigs and sheep. Volume selector measurements on the same server confirmed the effective baby and adult collision bounds.
    - The entity type generator uses these values for shared collision checks. Bedrock clients receive the base dimensions and the age scale as separate fields.
- `player_geometry.json`
    - adapted from [GeyserMC/Geyser](https://github.com/GeyserMC/Geyser/blob/master/core/src/main/resources/bedrock/geometries/geo.json) (MIT License)
    - Provides valid standard wide and slim Bedrock player geometry for Java Edition player skins.
    - See `LICENSE-GEYSER` for the source license and copyright notice.

The Java-to-Bedrock skin conversion also uses Geyser's required-opacity masks under the same license.

### Bedrock 1.26.70

The [CloudburstMC/Data snapshot](https://github.com/CloudburstMC/Data/tree/1e0c2ffd2b6dc5f3c246dc2bd95733d5e06a75e3) supplies the creative inventory, item components, additional item definitions and block palette hashes. See `LICENSE-CLOUDBURST`. Sculith keeps previous server-assigned item IDs and appends new entries. `26_70.json` lists block hashes in Java state order, with `legacy_block` and `legacy` identifying fallback blocks and items for older clients. Existing states whose hashes changed use the previous Bedrock mapping on protocol 2225. Regenerate `block`, `item`, `bedrock_creative` and `entity_type` after registry changes, then rebuild the vanilla pack with `python3 packs/sculith-vanilla/build.py`.

### Explorer maps

Bedrock uses two separate number sets. The auxiliary value on `filled_map` selects
the localised item variant. The decoration number selects the symbol on the map.
For buried treasure these are 5 and 4, respectively. Both Bedrock protocols send
a white decoration tint and a rotation of 8 for the destination.

The reference captures used BDS 1.26.71.1 and 1.26.63.1. For each server, a local
test world gave a player the result of one `exploration_map` loot function per
destination. We checked the inventory variant and the first fixed decoration
for all 23 destinations. The unmodified shipwreck loot table gave the same
treasure variant. [Geyser's map item table](https://github.com/GeyserMC/Geyser/blob/1e292fe20d4a38bf5230cb49df1ebfa85af50a12/core/src/main/java/org/geysermc/geyser/item/type/MapItem.java)
provides a second reference for dedicated item types. Sculith uses the translation
key on a camp map to distinguish the eight biomes. It leaves an unspecified
destination generic.

### Creative group separators

Bedrock 1.26.71.1 sends empty item stacks for the 36 unnamed groups in its
creative catalogue. The source JSON uses `minecraft:air` for these placeholders.
Code generation maps them to an empty icon. Leave the registered air item ID
unchanged. Compare stacks by looking up each server's runtime IDs in its own
item registry. Sculith also lists chiseled soulshale in the creative inventory.

## Particle identifiers

The command table in [bedrock.rs](../../crates/sculith-command/src/argument_types/particle/bedrock.rs) uses the 194 particle identifiers from [Mojang's v1.26.70.3 samples](https://github.com/Mojang/bedrock-samples/tree/8f675ac1018d3c170a8cc1027421275c7867ad2b/resource_pack/particles). The [v1.26.60.5 samples](https://github.com/Mojang/bedrock-samples/tree/15701fa9c13923f12662984c32c124327e40e3d3/resource_pack/particles) have the same 192 identifiers apart from the two freezing effects. Only names are used. The Java fallbacks are Sculith's approximations.

To refresh the table, compare the particle_effect.description.identifier fields by name across both versions. Check shared names against the Java registry and test commands both with and without Java options. Keep older hosts and plugins on their existing numeric IDs.
