# Worlds & Storage

Sculith supports **Anvil**, **Linear**, and **Pump** world storage formats, plus importing existing Minecraft: Bedrock Edition worlds.

### Java world versions

Sculith can serve Java 26.4 and 26.4.1 clients while keeping a shared 4×4×4
biome grid per section on disk. Each sample covers a 4×4×4 block region.
The server expands this grid when sending chunks and biome updates to those
clients. Biome edits still use the shared grid.

Keep your original world and test a copy before migrating. Sculith rejects
worlds with a newer `level.dat` than its supported data version (5023).
Mixed region files may also contain newer chunks. Sections with separate
`noise_biomes` or mixed block-resolution biome data cannot be loaded safely.
The loader rejects these sections to prevent overwriting the original biomes.

## World Configuration

Create a flat world in `server.properties`:

```properties
level-name=my_flat_world
level-type=FLAT
```

Sculith persists the generator type and world seed in the world save so subsequent restarts keep the same layout.

Add these settings to `server.properties` and restart to override the saved world settings:

```properties
spawn-mobs=false
spawn-monsters=false
generate-structures=false
```

| Setting | Effect when `false` |
| --- | --- |
| `spawn-mobs` | Stops natural spawning of mobs, including hostile mobs. |
| `spawn-monsters` | Stops natural hostile mob spawning while `spawn-mobs` is enabled. |
| `generate-structures` | Stops registered structures such as villages and strongholds from generating in new chunks. |

Each setting accepts `true` or `false`. Leaving a key unset uses the world's saved setting. At first load during each server run, the spawn settings initialize each world's `spawn_mobs` and `spawn_monsters` gamerules. You can change those rules in-game during the run, and normal world saves persist the resulting values.

From the server directory, run `.\sculith.exe --check` in PowerShell or `./sculith --check` on Linux to see which overrides will be applied. Advanced options use dotted keys such as `engine.world.autosave_ticks=6000` in `server.properties`.

Autosave writes each named world's game rules and Overworld weather to its own save directory. Dimensions that share a save directory share the same level metadata.

## Allow and deny blocks

Sculith 0.2.5 and later support Bedrock build markers in the base engine and with Sculith Vanilla. Place them from the server console in a loaded area. The following commands change two blocks. Use a copy of the world and choose coordinates that are safe to replace.

```text
setblock 10 60 8 minecraft:deny
setblock 10 70 8 minecraft:allow
```

At X 10 and Z 8, players cannot build or break at Y 61 through 69. At Y 71 and above the usual rules apply. Each column uses the nearest marker below the edit. Ordinary players cannot edit the markers themselves. Remove the upper marker with `setblock 10 70 8 minecraft:air` to extend the lower rule again. Adjacent columns are independent.

Bedrock receives its native blocks. Unmodified Java clients see lime concrete for allow and red concrete for deny. Ordinary concrete never creates a rule. Use server commands to manage markers. There is no new inventory item or resource pack requirement.

`sculith:world.builder` bypasses the column check and defaults to operator level 4. [Roles](roles.md) can override the default. Spawn protection, game mode, and plugin cancellation still apply.

Sculith checks the blocks that a player actually changes. The checks cover placement, breaking, buckets, fire, sign edits, tool use, waxing and plant growth from bone meal. A player can still open a chest or door and use a lever.

In Adventure mode, `can_break` must match the block being mined. For placement, tools and buckets, `can_place_on` must match the block the player clicks. The destination still needs build permission.

- Placing or breaking a bed needs access to both halves. Breaking either half in survival drops one bed when drops are enabled.
- Joining or separating a double chest and waxing or scraping a linked pair of copper blocks require access to both halves, including across chunk boundaries. Sneak and click the ground beside a chest to place a separate one.
- Doors and small dripleaves need both cells for placement. If a plugin changes the top cell during placement, the player keeps the item. Breaking a waterlogged chest leaves water behind.
- If a plugin revokes build access during mining, the block stays in place. In Survival, switching tools during the break event also cancels the break without drops or tool wear.
- Players in Survival or Creative can edit an unwaxed sign within reach. The server checks access when the editor opens and again on save. Only the opened side changes, even when Bedrock sends both sides.
- Back up the `poi` directory with the world. Sculith reads Java's three-integer `pos` array and the older separate `x`, `y` and `z` coordinates. When a region is saved, untouched slots keep their original bytes and timestamps. If a record belongs to another region or a slot cannot be read, the server reports any attempted edit to that slot and preserves its original bytes. Other chunks and regions can still be saved.
- Lighting a Nether portal requires access to every block inside the frame. If protection or a plugin prevents ignition or portal creation, the fire charge stays in the inventory and flint and steel lose no durability.
- A player can fertilize grass next to a restricted area. The new plants stay out of denied columns.

Manage commands, natural growth, redstone, explosions, flowing fluids and direct plugin edits separately. Back up the save before putting markers in an older server's world.

## Scoreboard Saves

Sculith stores shared objectives, scores, display slots, and teams in
`.sculith-scoreboard.json` in each dimension's storage folder. Autosave,
`save-all`, and a normal stop save that file. Each named world has its own
scoreboard, even when several worlds use the same dimension type.

Use `/scoreboard objectives setdisplay sidebar <objective>` to show an
objective. The other shared slots are `list` and `belowname` (`below_name`
also works). Omit the objective to clear the slot. Bedrock replays the
configured slots when a player joins or changes worlds.

A copied Java world with only `data/minecraft/scoreboard.dat` starts with an
empty Sculith scoreboard.

## Resuming partially generated chunks

A vein can cross into a neighboring chunk before that chunk finishes generation.
Sculith records the last terrain step so restarting the server or leaving the
area does not run surface generation over those blocks again. Anvil and Linear
store `SculithTerrainStep` alongside `minecraft:terrain`. Pump uses two flag bits
in the existing header. Fully generated chunks need no conversion.

Legacy `minecraft:surface` and `minecraft:carvers` saves resume after the named
step. For an older `minecraft:terrain` save without a step, Sculith resumes
after noise generation as earlier versions did. Updating cannot restore blocks
already overwritten in a finished chunk. Keep a backup before changing versions,
including before a downgrade to a server that cannot read the step.

## Structure spawns in copied Java worlds

Keep every region file for the dimension. A fortress piece in one chunk can
refer to the start of the fortress in another. For completed terrain Sculith
reads the saved `structures.starts` and `structures.References` before turning
on natural spawns. A missing referenced column leaves the corresponding
spawn area inactive. An explicitly empty `structures` tag stays empty.

Sculith retains this data across a lighting rebuild and saves to Anvil or
Pump. Older servers may drop the extra Pump field when saving a chunk.
Back up the world before updating and restore the backup if you roll back.

With the full vanilla pack, hostile spawns use per-player limits. In overlapping
areas, each player covering the destination needs a free slot. A full area
does not consume slots in an unrelated area. The base server and individually
selected modules also check a world-wide monster limit. The rules for other
mob categories stay the same.

A chunk with no saved structure tag still uses the current generator.
Keep the seed, dimension and generation settings with such worlds.
The Bedrock importer does not reconstruct Java structure starts from blocks.

## Backing Up a Stopped World

Use the [offline snapshot tool](world-snapshot.md) to create, verify, and restore
a save without overwriting the original world.

Keep player files together with the worlds and `.sculith-maps.dat`. When a
player saves with a trading screen open, `SculithMerchantInputs` holds the
two payment slots. On login Sculith returns the unused items to the inventory
or cursor. If both are full, open a trading screen to retrieve any remainder.
Before downgrading, collect those items, close trading screens and save again.
Older builds do not read this field.

When an End ritual is in progress, the fight record stores a `ritual_id`
that also identifies the crystals it controls. Earlier builds may reject
this field. To roll back, restore the End terrain, entity regions and
`.sculith-dragon-fight.json` together from the same pre-upgrade backup.
Mixing records from separate runs can leave a crystal linked to a past ritual.

## Recovering an unreadable region

If the server reports an unreadable chunk, note its world, dimension, coordinates
and file path. A failed read can delay travel or keep an area unloaded. Missing
chunks in a healthy region are still available for new terrain generation.

For Anvil and Pump, overlapping locations or broken region headers block writes
to that file. The server can still read independent valid entries. An unreadable
entity record can also block discovery of a saved End fight.

If an actor moves into a region the server cannot read, a direct world save
reports an error before clearing its previous column. After recovery, check
the UUID and position from the last successful save. A pending checkpoint
can delay further saves until its journal has been replayed.

1. Stop the server and keep a separate copy of the affected world and logs.
2. Restore a verified offline snapshot into a new directory. Keep the terrain,
   entities, points of interest and dimension data from the same snapshot.
   Preserve Anvil external `.mcc` records and pending `.sculith-journal` files.
3. Start the copy with the same pack and seed. Visit the affected coordinates,
   verify portal destinations and entity counts, then stop and reopen it.
4. Switch to the restored copy only after it survives another save and restart
   without read or write errors. Keep the original until recovery is confirmed.

## Importing Bedrock Worlds

Sculith can import saved Bedrock `1.26.63` Overworld, Nether, and End terrain from a world folder or an exported `.mcworld` archive into a new Anvil world.

1. Stop the source Bedrock server and back up the world.
2. Run the importer from your Sculith server directory into a fresh destination folder:

```sh
sculith --import-bedrock-terrain "/path/to/bedrock-world" world
```

3. Set `level-name=world` in `server.properties` (if using a non-default folder name) and start Sculith.

To import selected players, run `--inspect-bedrock-world` to find the source
record keys. Create a JSON array pairing each selected key with the player's
destination server UUID.

```json
[
  {"source": "player_0123456", "uuid": "01234567-89ab-4cde-8f01-23456789abcd"}
]
```

Pass `--player-map players.json` to both inspection and import to validate the
selected records before creating the destination. Players using the source
world's default game mode inherit its saved `GameType`.

### Imported Data

Sculith records which container contents it could read when it imported a
Bedrock world. Storage format 15 preserves regular and extended Freezing
potions, including splash and lingering bottles and tipped arrows. Older
imports keep their original export limits. To use these items with an older
import, import a stopped copy of the Bedrock world into a new directory.
Keep the existing world and its version marker intact.

- Mapped blocks and biomes across Overworld, Nether, and End
- World seed, spawn position, time of day, ticking areas, and supported game rules
- Saved world difficulty (Peaceful, Easy, Normal, or Hard)
- Pending standalone water and lava updates due within 256 ticks. Sculith keeps the earliest eligible update per block and reports skipped or merged entries.
- Health, hunger, saturation, and exhaustion for selected player records
- Personal spawn locations for selected players, anchored to the imported world and their saved respawn dimension
- Supported chest and barrel inventories (slots, counts, potion variants, enchantments)
- Ordinary mob spawners with a supported shared mob ID, stock display settings, and the saved delay, count, and range parameters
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

Add `--include-world-state` to copy the saved difficulty, time of day, weather,
supported game rules, and changed Overworld spawn coordinates to the exported
world. The template keeps automatic spawn height when the saved spawn position
still matches the imported position.

Before starting the exported world on Bedrock Dedicated Server, set
`difficulty` in `server.properties` to match the difficulty you want to keep.
BDS 1.26.71.1 applied that setting when it opened the world. In three copies
exported at Normal, BDS saved Peaceful, Normal and Hard respectively after
starting with those settings. The inventory and Ender Chest contents were
unchanged.

Add `--include-spawner-state` to copy the seven saved numeric settings of
ordinary mob spawners at their original positions. The imported world must
come from a build with spawner import support. Export requires the mob ID to
match the template. Trial spawners and custom spawn data are outside this
migration format.

```sh
sculith --export-bedrock-storage bedrock-copy world bedrock-export --include-spawner-state
```

Reuse the import player map to copy selected player state into the template.
Each `source` identifies an existing Bedrock player record and `uuid` selects
the saved Sculith player.

```sh
sculith --export-bedrock-storage bedrock-copy world bedrock-export --player-map players.json
```

This copies the dimension, position, and facing of living players in the primary
world's Overworld, Nether, or End, along with health, hunger, saturation,
exhaustion, and experience level and progress. Bedrock position precision and
attribute limits apply. The export keeps the template's player identities,
inventories, game modes, and respawn points. A missing player record or an
unsupported value leaves the destination unpublished.

Add `--include-player-inventory` to copy the selected player's 36 carried
slots and selected hotbar slot. The export derives the Bedrock main-hand item
from that slot. The template supplies equipped armor, the off-hand item, and
the ender chest. The inventory copy requires item stacks that can round-trip
through both formats. The export reports an unsupported stack or an invalid
slot before publishing the destination.

```sh
sculith --export-bedrock-storage bedrock-copy world bedrock-export --player-map players.json --include-player-inventory
```

Use `--include-full-player-inventory` to copy the carried slots, equipped
armor, off-hand item, and all 27 ender chest slots from the same player save.
The export applies the groups together so that moving an item between them
also clears its former slot. Equipped items follow Bedrock's slot rules.
Both inventory options require `--player-map`.

```sh
sculith --export-bedrock-storage bedrock-copy world bedrock-export --player-map players.json --include-full-player-inventory
```
