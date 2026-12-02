# Worlds & Storage

Sculith supports **Anvil**, **Linear**, and **Pump** world storage formats, plus importing existing Minecraft: Bedrock Edition worlds.

## World Configuration

Create a flat world in `server.properties`:

```properties
level-name=my_flat_world
level-type=FLAT
```

Or in `sculith.toml`:

```toml
[world]
default_level_name = "my_flat_world"
generator = "flat"
```

Sculith persists the generator type and world seed in the world save so subsequent restarts keep the same layout.

## Importing Bedrock Worlds

Sculith can import saved Bedrock `1.26.63` Overworld, Nether, and End terrain from a world folder or an exported `.mcworld` archive into a new Anvil world.

1. Stop the source Bedrock server and back up the world.
2. Run the importer from your Sculith server directory into a fresh destination folder:

```sh
sculith --import-bedrock-terrain "/path/to/bedrock-world" world
```

3. Set `level-name=world` in `server.properties` (if using a non-default folder name) and start Sculith.

### Imported Data

- Mapped blocks and biomes across Overworld, Nether, and End
- World seed, spawn position, time of day, ticking areas, and supported game rules
- Supported chest and barrel inventories (slots, counts, potion variants, enchantments)
- Supported livestock (dimension, position, age, health, appearance)

> [!NOTE]
> Always test imports against a copy of your world. Unsupported formats abort before writing.

## Exporting Edits to a Bedrock Template

Use stopped copies of the Bedrock template and the imported Sculith world. Export
to a new directory.

```sh
sculith --export-bedrock-storage bedrock-copy world bedrock-export --include-block-edits
```

Block edits include supported dry replacements and adding or removing source
water from a waterloggable block with a transparent dry state, such as a half slab.
Water changes retain the original
Bedrock foreground block and update its second storage layer. Reimport the
export to check the result. Columns with pending block or fluid ticks are
rejected when exporting block edits.
