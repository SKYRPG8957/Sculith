# Compatibility

The current source supports these direct connections. For a downloaded build, check its release notes. See [earlier releases and proxy setup](java-version-compatibility.md).

| Edition | Game version | Protocol |
| --- | --- | --- |
| Bedrock | 1.26.71, 1.26.70 | 2259 |
| Bedrock | 1.26.63 | 2225 |
| Java | 26.4.1 | 779 |
| Java | 26.4 | 778 |
| Java | 26.3 | 777 |

The current shared-world checks use Bedrock 1.26.71 and Java 26.4.1 protocol clients. Separate checks cover earlier protocols. Automated checks cover terrain delivery, operator promotion and reconnects, first-join form responses and resource pack transfer. These checks cannot confirm how a game app renders the terrain, forms or packs, or how smoothly it runs.

Packet observers see the shared packet layout before per-client encoding. Plugins that need the negotiated Bedrock version should use the numeric protocol field. Older plugin version enums report `Unknown` for 2259.

## Gameplay and data

Bedrock inventory requests commit one at a time. Moving a crafted result, paying for it and dropping it are part of the same request. A rejected transfer refreshes the menu from the server. Java players receive public block data on chunk load and during play. Containers and command editors send their contents separately when opened with the required permissions.

Players on both editions share movement and collision checks. Server teleports reset both the movement budget and the airborne timer. With `allow-flight=false`, Survival and Adventure players who remain unsupported in the air for more than 80 simulation ticks at normal gravity can be disconnected. Slower gravity extends the limit. Flight permissions, gliding, riding and levitation exempt a player from this timer. Keep the movement and elytra checks enabled for public survival worlds. A protocol test can check position corrections, but visible stutter and frame rate require the game client.

The full pack includes the Java 26.4 additions (28 items, including 25 blocks, plus the frostbite and ice ball entities). Bedrock clients on protocol 2259 receive the new block states and creative entries. Bedrock 1.26.63 uses older block appearances. Java 26.4 and 26.4.1 receive the new IDs on a direct connection. Clients routed through a 777 backend and direct 26.3 clients receive older equivalents for the new blocks, items and entities.

In the full pack, unopened igloo chests have a separate 30% roll for the Flurry music disc. The main ancient city chest pool includes chiseled soulshale with weight 3 out of 87 per roll. Custom loot tables take precedence. Opened containers keep their inventory.

New terrain in normal worlds can contain Ice Caves. Java 26.4 and 26.4.1 receive the biome in their configuration registry. Both chunk delivery and `/fillbiome` send 4,096 biome entries per section to those clients. Java 26.3 receives 64 samples per section, one from the lowest X, Y and Z corner of each 4×4×4 cell. Bedrock 1.26.71 uses biome 196. Java 26.3 and Bedrock 1.26.63 display the same cells as Frozen Ocean. Saving and loading retain the Ice Caves biome, even after an older client visits. Existing terrain stays in place. Use a new world or visit ungenerated chunks to see natural caves.

The full pack applies `/fillbiome` to the exact block bounds. The volume limit follows `minecraft:max_block_modifications`. The result counts only changed blocks. Java 26.4.x and both Bedrock protocols receive the detailed grid. Native saves retain split cells by biome name alongside the old quart grid. Editors that discard Sculith chunk data can discard these fine edits. Test upgrades on a world copy and keep the original before downgrading. Base and partial packs still edit quart cells.

With the full pack, `/time set night` advances to the next night marker and preserves elapsed days. Numeric time is absolute. Use `/time query day` for the tick within the day and `/time query moon` for the tick within the eight-day lunar cycle. Surface slimes can spawn in both swamp biomes at Y 51–69, subject to light, the moon and the normal mob spawning rules. The new moon blocks surface spawns. Underground slime chunks keep their seed-based rule. The End has its own clock and no day or moon markers. From the Nether, specify the clock, e.g. `/time of overworld query time`. Explicit clocks stay within the current world's dimensions. The older `daytime` and `gametime` queries remain available for scripts.

Commands can store numeric results and success flags on a scoreboard. For example, after creating a dummy objective named `clock`, run `/execute store result score now clock run time query day`. Use `store success score` to distinguish a successful zero from a failed command. Each destination uses the world and score holders selected at that point in the command. This covers score destinations only. Missing or read-only objectives reject the command before the inner action runs.

A single regular, trapped or copper chest directly above a jukebox enables a playlist. The jukebox takes one disc at a time in slot order and swaps the previous disc back into the selected slot. The disc and next position survive restarts. A double chest disables playlist mode. Locked chests and unopened loot tables are skipped. Plugins can cancel either direction of the exchange.

Java 26.4 and 26.4.1 open the playlist menu and see the selected slot change as each disc starts. Bedrock and Java 26.3 viewers open the same 27 slots in a standard chest. Java 26.4 and 26.4.1 receive the playlist block property and the Flurry registry entry. Java 26.3 displays the older jukebox state and uses Cat for Flurry. Bedrock receives the occupied or empty state. These display mappings leave the saved disc intact. When a Java creative hotbar contains a valid data pack or inline song that the server cannot store, the original slot is sent back unchanged. Custom song playback remains unsupported.

Dispenser actions follow the item stack. The server uses the 26.4 defaults even when the activating player joined from another edition. [Dispenser settings and limits](java-version-compatibility.md#dispenser-actions) covers custom actions, stack removals and older Java clients.

Frostbite has zombie movement, ranged ice ball attacks and a three-second Freezing effect on melee hits. Ice ball damage depends on impact speed. A 1.26.63 observer sees a zombie and snowballs. Held and dropped items use the receiving player's registry, including when the player starts tracking an existing entity.

In powder snow, unprotected zombies can turn into Frostbites. Husks and drowned can turn back into zombies. Submerging a Frostbite's eyes in water also turns it back into a zombie. Conversion progress is saved with the mob. Both the source and destination must be enabled in the pack. The shared clock starts the conversion after 140 consecutive ticks in powder snow or 600 ticks underwater. Bedrock sees the same transformation, with the source mob's shaking animation and age-specific sound position. Bedrock 2225 skips unknown sound names.

Hanging icicles, pointed dripstone and sulfur spikes fall two ticks after losing their support. A falling tip can hurt an entity beneath it. An upward tip breaks in place when it loses support. A waterlogged tip leaves water behind. Bedrock 2225 and Java 777 use pointed dripstone for a moving icicle, just as they do for a placed icicle. On Bedrock, each broken section emits particles followed by a landing sound at the impact block.

Block placement and mining use the 26.4 tags for walls, stairs, slabs and tools. The server keeps a separate 26.3 tag list for older Java clients.

The full pack adds 21 crafting patterns and 31 stonecutter choices. Bedrock clients on protocol 2259 also receive six Freezing mixes. A partial pack must enable both the ingredient and the result for a new recipe to appear. Older clients keep their existing crafting catalogue. Double slabs drop two items and brittle ice needs Silk Touch. World datapacks can override the built-in loot tables for the new blocks and Frostbite.

Sculith selects the Bedrock item registry and creative catalogue by protocol. A 1.26.63 client sees the earlier block definitions for icicles and ice crystals. The newer double slabs and freezing potion variants stay out of its creative list. Scaffolding uses version-specific block states in chunks, updates and inventory icons. Switching clients preserves the server's item IDs.

With the full pack, Bedrock 2259 gets all 28 new items in the creative inventory.
Bedrock Dedicated Server 1.26.71.1 registers chiseled soulshale and suggests it
for `/give` and `/setblock`, but omits it from its creative list. Sculith includes
it in the stone brick group. On 2225 an existing stack appears as chiseled
deepslate and keeps its original server identity.

Freezing uses the same server-side effect for both editions. Brew ice balls
with awkward potions for 45 seconds of Freezing or add redstone to extend
it to 90 seconds. Bedrock protocol 2259 and Java protocols 778 and 779 receive the native effect.
On earlier clients the bottle or tipped arrow looks like Slowness and the
Freezing icon is omitted. The stored item and freezing damage stay the same.

[Sculith Vanilla](../packs/sculith-vanilla/README.md) is an optional server-side `.scpack`. With `vanilla-modules=all` the current 163 entity types and 1,686 item IDs are available to the engine. Select individual modules for a smaller server. The catalogue includes internal IDs and does not measure implemented or tested behavior. Optional rules cover snowball knockback and mob immunity to freezing, poison and weakness. The tables below describe engine capabilities with the relevant content enabled.

In the full pack, a fully charged diamond sword deals 7 damage and a diamond axe deals 9 before armor. Each level of Strength adds 3 and each level of Weakness subtracts 4. Critical hits multiply the weapon damage before enchantment bonuses. Sweeping attacks check enchantments separately for each secondary target. Changing the main-hand item type resets attack recovery. Durability changes preserve it.

When natural regeneration is enabled in the full pack, a wounded survival player with 20 food and positive saturation heals every 10 ticks. The amount is the lesser of 1 health point and saturation divided by 6. With 18 or more food and no fast recovery, the player heals 1 point every 80 ticks. Each point adds 6 exhaustion, which begins draining on the next tick. The Hunger effect adds 0.005 exhaustion per level each tick.

The full pack sets `minecraft:max_entity_cramming` to 24 for a new primary world. Existing worlds keep their saved value, including 0. Use `/gamerule minecraft:max_entity_cramming 24` to change it in the current world. Extended Poison and Regeneration last 90 seconds with the full pack. Explicit custom durations still take precedence.

Full-pack natural monster limits apply to each player's simulated chunks, including the corners. A shared column needs room under every owner's cap. A player still has to be within the 128-block spawn radius. Natural and chunk-generation spawns use a slot. Commands, spawners, fixed structure occupants and fresh plugin summons leave those slots free. A Rust plugin can explicitly select `CreatureSpawnReason::Natural` when calling `World::spawn_creature`. Older saves without origin data keep their previous counting behavior. This setting does not protect a mob from despawning.

Before switching to Peaceful, back up the world. Active mobs excluded from Peaceful despawn on their next despawn check, including named zombies and curing zombie villagers. Raising the difficulty allows new spawns and does not restore the removed mobs. Ordinary piglins, shulkers and the Ender Dragon are allowed. Use `spawn-monsters=false` to limit natural monster spawning while preserving the difficulty.

The `/effect` command accepts living entities. The duration of Saturation, Instant Health and Instant Damage is in ticks. Omitting it applies the effect once. For example, `/effect give @s saturation 5` feeds the player for five ticks. Speed and other timed effects use seconds. Use `/effect clear @s saturation` to stop a continuing effect.

With the full pack, a one-second effect has one tick left after 19 ticks and expires on tick 20. A shorter, stronger command effect can temporarily cover a longer, weaker one. Both durations count down together. Hiding particles also hides the icon. Single-tick instant commands take effect on the next entity tick, so a frozen mob waits for the next step. Direct plugin replacements keep their existing behavior.

Saves follow each edition's profile UUID by default, even when the Microsoft account or display name is the same. On a server with direct authentication, both players can opt into [one shared save](player-links.md). The server keeps permissions and profile UUIDs separate. Using the shared save requires signing out of the other edition.

| Area | Bedrock | Java | Current Status |
| --- | --- | --- | --- |
| Joining, movement, building | Supported | Supported | Both editions join the same world and synchronize movement and block edits. |
| Mining corrections | Supported | Native | When the server rejects an early Bedrock break prediction, it restores the block, its block actor data and any water layer to the player. This preserves the link between the two halves of a waterlogged chest. |
| Player equipment | Shared | Shared | On entering tracking range, Java clients receive the player's current selected stack after the spawn packet. The selected slot can change while the player is out of range. |
| World clocks and rules | Shared | Shared | Named worlds keep independent deadlines, time, weather, and game rules across transfers and reconnects. |
| Daylight and foraging | Partial | Partial | In worlds with the corresponding mobs, unprotected skeletons avoid sunlit routes. Foxes can shelter, rest, carry a dropped item or harvest ripe berries. Turning off mob griefing prevents harvesting and ground pickup. |
| Spawn equipment | Shared | Shared | For gear eligible for random enchantments, the server rolls a cost from 5 through 5 + floor(17 × local difficulty multiplier). The item, allowed enchantments and existing components constrain each roll. Fixed raid rewards keep their prescribed levels. |
| Enchanting books | Shared | Shared | The enchanting table takes one book from a stack. A successful roll stores the enchantments on that book and charges the selected tier in levels and lapis in survival. |
| Animal husbandry | Shared | Shared | Adult cows, mooshrooms and goats give milk. Feeding young animals shortens growth time. Parents retain breeding cooldowns after a save. |
| Bone meal | Shared | Shared | Both editions can grow sugar cane to three blocks and spread supported small flowers using the shared Bedrock rules. |
| Guardian beams | Shared | Shared | Guardians and elder guardians lock on, charge and damage the same target. Losing sight of a target interrupts the charge. |
| Breeze attacks | Shared | Shared | A breeze needs its wind charge enabled to shoot. A wall or a change of target interrupts the shot. |
| Nether portals | Shared | Shared | When creating a portal, the server checks the expected landing and the traveler’s reach across both faces against the return search. Existing portals still take precedence. The search scales the last position that touched the portal, even if the player moves before the transfer starts. The ten-tick player cooldown starts again when the destination accepts the portal transfer. The first search reads the frame and its exit clearance. A wider portal can trigger additional terrain loads even if only one column lies inside the search area. Travelers entering at the same time can use the first new frame in range. Non-player passengers move with the vehicle. If a saved passenger UUID conflicts at the exit, the group stays in its original world. A plugin can cancel or redirect a player’s transfer separately. |
| Beacons | Shared | Shared | Each viewer has a separate payment slot. Java shift-click deposits a single payment item into an empty slot. Larger stacks move between the hotbar and inventory. Split a stack first to pay with one item. The selected effects and pyramid belong to the world. Closing a menu returns unused payment. A close packet for a previous window ID leaves the current payment in place. On restart an unspent item from the last player save goes to the inventory, then the cursor. If both are full it waits for the next beacon menu. Pulses preserve a stronger effect or a longer effect of the same level. A longer, weaker potion can resume when a stronger beacon effect ends. Both durations continue to count down and survive a player save. |
| Drinking potions | Shared | Shared | In survival, a drink consumes the original stack in the hand that started the action. Switching away and back or cancelling before the last tick leaves both the potion and the player's effects unchanged. |
| Splash effects | Shared | Shared | Range uses the projectile and target boxes, with a vertical search margin of two blocks. Water bottles extinguish burning targets. Splash and lingering water can put out fires, campfires and candles. |
| Lingering potions | Shared | Shared | A direct hit places the cloud at the target’s feet. The first pulse is at tick 10. A target can receive another pulse 20 ticks later. The default duration multiplier is 0.25 and instant effects have half strength. A cancelled `AreaEffectCloudApplyEvent` leaves the per-target delay and radius cost unused. |
| Thrown potions | Shared | Shared | A successful splash or lingering throw counts once. A cancelled spawn leaves the original item, custom cooldown and use counter untouched. Replacing the selected stack during a plugin callback cancels the throw. |
| Bulk block edits | Shared | Shared | Java receives section updates. Bedrock can receive 16 or more changes in the same section in batches of up to 128 positions, including the water layer. A block with extra data or a packet observer keeps individual Bedrock updates for the section. |
| Sculk | Partial | Partial | A shrieker within eight blocks can hear a player's sensor activation. Each leg travels separately and both can be blocked by wool. On arrival, the receiver waits for its chunk and eight neighbours to be loaded and ticking. An explicitly forced chunk, including a Bedrock ticking area, can receive on its own. An adjacent amethyst block relays the original frequency, even if distance has reduced the redstone power. Damage to a cow registers at frequency 7 and death at 15. These signals do not credit its attacker with a warning. A player hitting an armor stand, knocking an item out of a frame or breaking a painting can trigger a shrieker. |
| Redstone | Partial | Partial | Sculk sensors receive movement, block interactions and explosions across chunk edges. Landing produces frequency 2 unless the traveler sneaks or lands on wool. Opening the first view of a chest and closing the last view cause separate vibrations. Extra viewers still affect trapped chest power. Wool can block the signal. A powered activator rail dismounts passengers through the normal vehicle exit and dismount events. Old daylight detectors with saved lighting may need a block update nearby. Stacked hoppers tick in placement order while loaded. With an empty lower hopper, the first item reaches the chest on tick 8 when the upper hopper goes first, or tick 9 when the lower one pulls first. During `/tick sprint`, a pending inventory write can slow the sprint so hoppers preserve their eight-tick cadence. |
| Generated structures | Partial | Partial | New shipwrecks resolve stair corners, fence connections, doors and water against the rotated hull across chunk boundaries. Shoreline elevation and waterlogging can still depend on which adjoining chunk finishes first. Swamp huts check the surface biome at the chunk center. The locator uses the same test. The fence posts connect to the walls. Jungle temple traps retain the climbing wire and the four-way junction. Existing saved blocks are left in place. |
| Structure spawns | Partial | Partial | Fortresses, outposts and ocean monuments use structure-specific spawn lists. Spawns still depend on live blocks, light and player distance. Monsters outside every player’s simulation range stay in the world without taking a natural spawn slot. A new monster needs a free slot for every player whose spawning area includes its destination. The base server and individual modules also enforce a world limit. The full pack uses only the per-player monster limits. Completed Java columns use [saved structure starts and references](worlds.md#structure-spawns-in-copied-java-worlds) when present. Keep the original seed and generation settings for columns without that information. |
| End progression | Shared | Shared | Defeating the dragon opens the exit. Four crystals on the portal rim start the next fight. The first kill awards an egg and bonus XP once, subject to the world rules. |
| Dragon attacks | Shared | Shared | The dragon, its fireballs and breath tick in loaded arena chunks beyond player simulation distance. Projectiles can hit the head, neck, body, wings and tail. A piercing arrow counts all parts as one target. A successful mace smash resets the player's fall distance. Critical hits use the dragon's actor ID. Bedrock sends one actor ID for melee attacks. The server uses the first reachable part along the line of sight, falling back to the closest part in reach for off-centre taps. A perched dragon repels arrows, tridents, thrown items and wind charges. Arrows from a dispenser cannot reduce the dragon’s health. Bedrock receives growl, launch and impact sounds and a short trail from the mouth before the breath cloud appears. |
| Dragon damage | Shared | Shared | Flying wings can push and deal 5 damage. The head and neck deal 10 before reductions. Cancelling the push does not cancel damage. Blasts test distance and exposure per part. Overlapping hits share one damage cooldown. The linked crystal restores one health point every ten ticks. Destroying it delivers a ten-point head hit after the blast. A stronger blast in the same tick takes precedence. |
| Restoring the End | Shared | Shared | Back up the End world together with `.sculith-dragon-fight.json`. An active ritual stores an ID in the fight record and on the participating crystals. [Restore both from the same backup](worlds.md#backing-up-a-stopped-world) before downgrading. A live dragon resumes circling. The server looks for its saved UUID even outside player view. Worlds without a fight UUID recover a dragon and surviving crystals on the first arena scan. Multiple dragons can make that choice ambiguous. |
| Resuming a fight | Shared | Shared | A dying dragon resumes its saved death timer. A dead legacy dragon without a timer pays only the last XP installment to avoid repeating earlier rewards. Fireballs keep their velocity. Breath clouds retain age, radius and effects. Per-target reapplication timers restart on load. |
| Shulkers and flight | Partial | Partial | Shulkers seek visible targets, shoot homing bullets and can teleport when hit. Elytra boosts consume one rocket in survival. Client animation and frame rate need separate in-game checks. |
| Maps | Projected | Shared | The server samples loaded terrain while a player holds a map. Copies share changes. A glass pane locks a snapshot and paper expands an unlocked map up to scale 4. Back up `.sculith-maps.dat` with the worlds. Maps only survey their original world. |
| Trading | Shared | Shared | A saved player keeps unused payments from an open trade. The result preview belongs to the offer. If the bag and cursor are full on return, open a trading screen to collect the rest. [Back up player data with the world](worlds.md#backing-up-a-stopped-world). |
| Explorer maps | Projected | Shared | In worlds using the noise generator, loot tables and cartographers can locate a structure, draw the coast and mark the destination. Bedrock uses native map variants for 23 destinations, including the eight named camp biomes. A renamed map keeps its custom label. A shipwreck can point to the same treasure more than once. Explorer maps skip missing and invalid starts in complete, saved chunks. For unloaded regions this check reads Anvil data. Other formats use the loaded world or the generator. When a table skips previously claimed structures, the world remembers both the destination and the matching structure where the map was found. If the destination region is being saved, opening the chest can be retried without consuming its loot. A failed loot command releases its map reservations. Two maps with different IDs occupy separate slots. Before publishing an inventory checkpoint or a player backup, the server saves any newly issued maps. A late metadata save cannot drop those IDs. Keep the primary world's `.sculith-maps.dat` with the world and player data. Flat and custom generators do not resolve new destinations. |
| Trade previews | Projected | Native | Villagers and wandering traders use the viewer's item layout. Bedrock's menu and inventory use the same map ID, potion variant, display name and enchantments. The server checks the adjusted emerald or item cost and the optional second payment when the player takes the result. If another purchase is possible, the response includes a new result slot ID. |
| Item frames | Projected | Native | Bedrock sees a frame block in a free cell corresponding to the Java entity. The backing world block stays unchanged. Inserting, rotating and removing a held item use the same inventory on both clients. Overlapping frames and map images have separate limits. |
| Trial chambers | Partial | Partial | Trial spawners track participating players, spawn waves and enter cooldown. Vaults validate key type and remember the last 128 rewarded player IDs. This covers encounters in placed rooms. The pack does not change structure distribution. |
| Village raids | Partial | Partial | The `raids` module includes the five wave types. Winning credits the participating players who killed raid members, including kills with their own arrows. Back up the world with its `.sculith-raids.json` file. Restored waves wait for their chunks to load. Villager trading is separately selectable. |
| Beekeeping | Partial | Partial | Occupants persist in the nest or hive. Bees gather nectar at flowers and return to make honey. Bedrock receives the nectar property on spawn and as it changes. |
| Rails | Shared | Shared | Normal placement, `/setblock` and `/fill` connect a new rail to adjoining tracks before updating power. Strict command writes preserve the supplied state. A powered straight rail can start a stationary cart away from a solid end stop on either axis. |
| Redstone machinery | Partial | Partial | Piston pushes use a 12-block limit and check slime and honey attachments. Repeaters use 2, 4, 6 or 8 game ticks. An observer starts its two-tick pulse after two ticks. Dispensers, droppers and crafters act four ticks after power arrives. Crafters use enabled slots and adjacent storage. Complex Java and Bedrock circuits can have different timing. |
| Constructed mobs | Partial | Partial | Building a golem or wither checks the material pattern and enabled content before consuming blocks. Copper golems sort stacks from copper chests, age over time and can turn into statues. Wax stops oxidation. |
| Archaeology | Partial | Partial | Brush a suspicious block with a loot table or saved item ten times to recover its contents. Loot survives interrupted digs. Falling suspicious blocks break on landing. A plain block placed by hand has no guaranteed reward. |
| Smithing | Partial | Partial | Use a template, a compatible base item and a material for each upgrade or trim. Partial packs must enable the inputs and result. Bedrock inventory requests are checked against recipe IDs. In-game previews need a client check. |
| Fishing | Partial | Partial | Reel in a bite for an item and experience. Enclosed pools exclude treasure. The loot table can roll enchantments, damage, and potion contents. |
| Axolotl buckets | Shared | Shared | Capture and release keep the variant, age and name. Feed with a tropical fish bucket to get a water bucket back in survival. |
| Piglin bartering | Partial | Partial | Offer one gold ingot to an adult piglin. An unpaid exchange is saved with the mob. |
| Warden | Partial | Partial | Vibrations, wool occlusion, sniffing, anger, roars and sonic booms share server state. The official clients' animations and sound mix need an in-game check. |
| Monster spawners | Partial | Partial | Block and minecart spawners share up to 64 weighted choices, with age, baby state, wool color, slime size, villager data and plain equipment stacks. With the full pack, block and minecart spawners ignore spectators and respect inclusive block and sky light limits in `SpawnData.custom_spawn_rules`. An explicit rule set replaces normal placement rules but still respects collision and Peaceful difficulty. A complete three-number `Pos` selects a fixed location in loaded terrain. A blocked location does not fall back to a random one. Passengers, item components and equipment loot tables are outside this subset. |
| Ticking areas | Shared | Shared | Operators manage persistent areas with `/tickingarea`. Both editions suggest the current world's area names for `remove` and `preload`. Changes are saved by autosave, world unload, and clean shutdown. |
| Force-loaded chunks | Shared | Shared | `/forceload add` and `remove` accept up to 256 chunks per region. Back up `sculith-forceload.json` with the world. It stores operator selections by dimension on autosave, unload and clean shutdown, with a 1 MiB metadata budget per world. `query` and `remove all` cover only those selections in the current dimension. Named ticking areas remain independent and temporary plugin tickets expire with the world session. |
| Region execution | Partial | Partial | Active regions advance eligible block, fluid, entity, and player work on their own deadlines; complex mob AI and selected interactions run in world phases. |
| Gameplay rules | Partial | Partial | With all modules enabled, players on both editions use Java melee damage and attack recovery. The core and partial packs retain the existing Bedrock damage rules. Some mob AI and status effects still differ. |
| Interaction reach | Shared | Shared | Both editions use Java's default reach. Survival defaults to 4.5 blocks for blocks and 3.0 for entities. Creative defaults to 5.0 for both. The server measures from the player's eyes to the target's bounding box. It allows one additional block for ordinary use, mining, and melee packets, and three for entity picking. |
| Attacks on removed entities | Ignored | Ignored | A delayed attack against an entity that has left the world is discarded and the player stays connected. |
| Survival death drops | Shared | Shared | The world's `keep_inventory` rule controls carried items, armor, off-hand equipment, and experience. With the rule off, eligible items and 7 XP per level, capped at 100 XP, drop on death. |
| Rejoining after death | Automatic in survival | Manual | Bedrock resumes the saved death in non-hardcore games once joining finishes. Both editions resolve the personal spawn in its recorded world. |
| Saved spawn facing | Shared | Shared | Both editions restore yaw and pitch at the saved personal spawn. The server reads Java 26.3 rotation fields and older horizontal angles. Pitch is limited to −90° through 90°. Older saves without pitch and position-only spawn setters use 0°. |
| Advancement progress | Shared | Shared | With advancement saving enabled, progress is stored by player UUID after logout and restored on reconnect or restart. |
| Command completion | Supported | Supported | Both editions receive permitted commands. Bedrock advertises complete lists for supported registries, refreshes pack entries after reload, suggests saved score holders from the player's current world, and offers every built-in advancement criterion, `/execute align` axis combination, and named color for `/team` and `/waypoint`. Java resolves nested suggestions in the command's target world and offers criteria for the selected advancement. |
| Bedrock command names | Supported | Shared names | Bedrock players can use either spelling in stock item stack, block state and summon arguments. For example, `/give @s web` and `/give @s cobweb` grant the same item. The original sender determines the syntax through `/execute as`. Command blocks accept both spellings because they have no stored editor edition. Existing IDs take precedence. Tags, predicates and block properties keep their shared syntax. |
| Placed command blocks | Shared | Shared | Creative operators can edit the command, mode, conditions, redstone requirement, and output tracking. Bedrock editors can set the delay for impulse, repeating, and chain blocks. Repeating blocks also support execution on the first active tick. Java edits retain timing settings. Active repeating blocks run once per game tick at the default timing. |
| Livestock variants | Projected | Native | Enable `cows`, `pigs` or `entity.chicken` individually or use the full pack. Both editions share climate and sound variants. |
| Actor IDs | Projected | Native | Bedrock receives namespaced IDs, including edition-specific names for evokers, zombie pigmen and tropical fish. Spectral arrows use the Bedrock arrow model. |
| Shared resource packs | Native | Projected | Mapped PNG textures, bitmap fonts, Ogg sounds, and static cuboid models compile from one Bedrock pack for both editions. |
| Shared forms | Native in 1.26.63 | Native dialogs from 1.21.6 | Simple, modal, and custom forms share response types. Java uses the dialog controls supported by its client version. |
| Raw Bedrock UI JSON | Native in 1.26.63 | Unavailable | Authored JSON UI files travel in the Bedrock pack. Cross-edition forms use the shared form API. |
| Camera attachment | Available in 1.26.63 | Spectator camera | Bedrock operators can attach a camera to a visible entity and reset it with `/camera`. The server detaches it on world transfer, respawn, or loss of entity tracking. |
| Distant terrain | Limited | Unavailable | Optional pack renders 8-, 16-, and 32-block terrain summaries beyond sent chunk view on Bedrock. |
| Bedrock world import | Shared | Shared | Imports Bedrock 1.26.63 LevelDB world folders or `.mcworld` files into Anvil storage with terrain, ticking areas, supported containers, ordinary mob spawners, entities, and player data. |
| Bedrock world export | Limited | Limited | Applies supported container inventories, block edits, world state, ticking areas, and existing mob spawner settings to a Bedrock template. A player map selects dimension, position, facing, vitals, and experience. The carried inventory option also copies the 36 carried slots and hotbar selection. The full inventory option adds equipped armor, the off-hand item, and the 27 ender chest slots. |

## Slime and magma cube combat

Both editions use Java 26.3 cube collision dimensions of 0.52 blocks times the
cube size. For a medium magma cube, the shared box is 1.04 blocks wide and
high. Bedrock Dedicated Server 1.26.63.1 uses a 1.02-block height at that
size. Sculith sends the cube size as the Bedrock variant for model scaling.
Cube contact damage uses the shared melee range, line of sight, and friendly
fire rules. When an iron golem overlaps an active cube, its collision pass can
trigger damage from slimes of size two or larger and magma cubes of any size.
[Bedrock behavior reference](https://github.com/Mojang/bedrock-samples/blob/v1.26.60.5/behavior_pack/entities/magma_cube.json)

## Interface support

Bedrock 1.26.63 is the native UI release target. The protocol 2225 test submits a custom form and checks that the authored `ui/server_form.json` arrives byte-for-byte in the required pack. Bedrock 1.26.60–1.26.62 share that wire protocol. Validate form rendering and the authored layout in the game app before qualifying another patch release for UI support.

Java 1.21.6 is the floor for native shared dialogs. The Velocity check exercises custom input, submission, and cancellation on every protocol from 771 through 777. Java 26.3 is the target for mapped dialog button sprites. [Shared forms and UI assets](resources.md#shared-forms) · [Java version compatibility](java-version-compatibility.md#shared-form-version-floor)

### Bedrock camera commands

An operator with permission level 2 can attach a Bedrock player's camera to
their own player or a live entity the client is tracking in the same world.

```text
/camera @s attach_to_entity @e[type=minecraft:zombie,limit=1]
/camera @s detach_from_entity
/camera @s clear
```

The server releases each attachment when the player changes worlds, respawns,
or stops tracking the entity. [Bedrock camera command reference](https://learn.microsoft.com/en-us/minecraft/creator/commands/commands/camera?view=minecraft-bedrock-stable)

## Plugin & Protocol Support

- **Native Rust plugins** use ABI 99 on the development branch. Spawner minecarts retain placement rules with their spawn data. ABI 98 added per-block biome edits. ABI 97 added the previous main-hand item type for attack recovery. Sculith 0.2.9 uses ABI 96, which queues packets for `PacketSentEvent` per connection and adds packet filters and time limits for plugins. Its callbacks now run after the server code that sent the packet has moved on. See [when sent packet callbacks run](packets.md#when-sent-packet-callbacks-run). ABI 95 changed hopper scheduling, per-connection chat state, the brewing recipe cache, player flight tracking and the planning of parallel entity ticks. Override `Mob::reaction_reach` if a custom mob acts more than 16 blocks away as soon as something hurts it. [Build them together with the server](resources.md#native-builds) so that Cargo selects the same dependency features for both. A player can hold one pending container click during a save. Recipe registration, player recipe sync, the crafting result slot and cooking block entities have changed layout. `ChunkSections` now records terrain progress. Sensors and shriekers now store the source of a pending vibration. `BlockEntity::on_block_replaced_with_state` provides the removed block's state ID and defaults to calling `on_block_replaced`. `MerchantScreenHandler::on_trade` receives the offer index and `&mut TradeRewards`. Use `defer` for rewards that need the player or inventory after the screen lock is released. Explorer map generation changes the layout of `MapManager`, `MapDecorationsImpl` and loot modifiers. Dispensers now keep pending loot until the first interaction. Sprint ticks now coordinate region writes through `CheckpointFence` and `Level`. Rebuild against the deployed server revision and Rust toolchain. Changed server layouts include `MobEntity`, `DispenserBlockEntity`, biome `Spawner`, `World`, `DragonFight` and `EndCrystalEntity`. Crystal fire in the End raises a cancellable `BlockIgniteEvent` without a player. Level reads now return `std::io::Result` from `load_columns`, `get_or_fetch_chunk`, `get_entity_chunk`, `get_or_fetch_entity_chunk` and `get_existing_entity_chunk`. The last call returns `Ok(None)` for a missing record. Handle a read error before creating or moving entities. The portal processor keeps the last contact position. `LivingEntity::fall_distance` now stores an `f64` in blocks. Code that uses `net::java::pending::PendingConnection::close_token` directly now receives `net::ConnectionClose`. Clones share `cancel`, `cancelled` and `is_cancelled`. Child tokens are unavailable. This change is internal to the Rust server and leaves the Wasm interface unchanged.
- **Wasm plugins** use SDK bindings for `sculith:plugin@0.1.0` and `sculith:plugin@0.2.0`. Existing binaries built with the previous package namespace continue to load. Both versions read the player's saved personal spawn through `get-respawn-location`. `set-respawn-location` records a forced spawn in the player's current world and persists it with player data. Stable v0.1 exposes shared forms, sounds, models, and packet events. Experimental v0.2 (`--features plugin-v0_2`) adds typed decoders for implemented Bedrock protocol 2225 packets. See [Packet Events](packets.md) and [Shared Resources](resources.md).

## Terrain Diagnostics

Set `RUST_LOG=info,sculith::terrain=trace` to inspect shared chunk loading, generation timings, cache hits, Bedrock transport credit wait times, and pre-compression payload bytes.

## Tick Diagnostics

Use `/tps` in game to see how many ticks your world completed over the last
second. MSPT measures server work. Use `/tps true` to keep both values on
your action bar and `/tps false` to hide them. Check frame rate in the game
client when investigating visible stutter.

In 0.2.4 and later, [grant access without OP](roles.md) and run `/tps detail` in the
affected world. The command shows a sample count until 100 simulation ticks
complete. It then reports the 95th fastest and the slowest tick in the last
100, plus the worst P95 across **every overlapping 100-tick interval** in up
to 1,200 recent ticks. The cost includes between-tick movement work charged
to the next simulation tick. Network-only steps do not count. Inactive worlds
can lose their sample history when the ticker prunes idle entries. Use a tick
capture for a full run, especially when diagnosing long stalls or restarts.

For a short built-in capture, run `debug start` and then `debug stop` in
the console (in-game commands use `/debug` and require permission level 3
by default). The existing elapsed time, tick count and TPS are followed by
available p50, p95, p99 and maximum timings:

- **Coordinator work** is the ticker's existing measured work interval;
  sleep, action bar updates and the final tick-end plugin callbacks are outside
  that interval.
- **Effective cadence work** is the value already used for server MSPT: the
  larger of coordinator work and the longest async job recorded since the
  previous ticker sample, not the sum of concurrently executing jobs.
- **Async simulation jobs** measures completed worker jobs individually,
  including independently scheduled world steps, regional work and dispatched
  world operations. This is not one sample per world tick and does not
  include time waiting in a worker queue.

Percentiles use 1 ms bins; `<13 ms` is an exclusive upper bound, and
`>=250 ms` is the overflow bin. The maximum is measured separately.
No worker, timer or sample allocation is added while the profiler is idle.
The profiling command does not measure client FPS, collect player data, or
write files.

At 20 TPS a tick starts every 50 ms. An independently scheduled world or
region can catch up after a brief stall. It runs one step at a time and
allows 10 overdue starts. If another stall occurs during recovery, the
scheduler measures progress from the largest delay in that stretch.
Each full tick of delay recovered allows one extra start, up to 19 overdue
starts in total. Repeated fluctuations cannot earn the same extra start
twice. A delay beyond 500 ms or 10 tick periods, whichever is shorter,
skips missed starts and keeps the original cadence. Regions that merge
or split wait for overlapping work to finish.

Set `RUST_LOG=info,sculith::benchmark=trace` for a short diagnostic run.
`SCULITH_BENCH_WORLD_LATE` records world dispatches at least one full tick
behind schedule. `late_ns` measures the delay at dispatch. `skipped` counts
the starts dropped at that point. A value of zero keeps the next start due
as soon as the running step releases the world.

### Recording tick phases

Set `SCULITH_BENCH_TICK_PHASES=1` before starting the server to collect elapsed times for world tick preparation, entity tracking, visibility checks, and packet queuing. Clean shutdown writes the bounded samples to `tick-phases.tsv`. Set `SCULITH_BENCH_TICK_PHASES_OUTPUT` to choose the output path.

The profiler reserves 8,192 slots at startup. World ticks and sampled chunk
batches share these slots. For a long load test, set
`SCULITH_BENCH_TICK_CAPACITY=65536` on the server. The profiler clamps the
value to 8,192 through 131,072 and allocates the queue only when profiling
is enabled. Field four in the `meta` row counts rejected records. A nonzero
count invalidates the run. Increase the capacity or shorten the capture
and repeat the measurement.

Set `SCULITH_BENCH_ENTITY_PHASES_OUTPUT` to a new path to also record detailed
entity timings. Match the rows by world UUID and tick. The elapsed times are
in nanoseconds for entity selection, regional assignment, parallel planning,
entity execution, rider updates, and spawn ordering. Each row includes the
number of tickable entities and whether planning and parallel execution ran.

Set `SCULITH_BENCH_TRACKER_PHASES_OUTPUT` to a new path to split the visibility
time between tracking moved entities and checking moved viewers. Match the rows
by world UUID and tick. The fields after the tick are the two elapsed times in
nanoseconds, the captured viewer count, the moved viewer count in that roster,
and a flag indicating that the second pass reused the full viewer snapshot.

Set `SCULITH_BENCH_PLAYER_PHASES_OUTPUT` to a new path to record the player
phase by world UUID and tick. The elapsed times in nanoseconds are packet
processing, player simulation, encoded chunk cache clearing, entity pushing,
and entity touch and pickup. These times cover the work in the world tick.

Two groups follow those five fields, first Bedrock and then Java. Each group
records the total input time, longest single player input pass, time spent in
passes that changed the player's chunk, and count of those passes. Durations
are in nanoseconds. A pass can process multiple packets. The crossing time
includes all input in that pass and is part of the total. Regional work done
outside the world input phase is excluded.

Set `SCULITH_BENCH_PRELUDE_PHASES_OUTPUT` to a new path to record world
preparation by world UUID and tick. The seven elapsed times in nanoseconds
cover regional navigation updates, block updates, synchronized block events,
active chunks, POI chunks, environment, and raids. Their sum is the
preparation time in the matching row of `tick-phases.tsv`.
