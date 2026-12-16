# Compatibility

Sculith accepts Bedrock **1.26.70 (2259)** and **1.26.63 (2225)** on one listener. The Java listener accepts **26.4 (778)** and **26.3 (777)** directly. See [earlier releases and proxy setup](java-version-compatibility.md).

Protocol clients joined a shared world on both Bedrock versions and Java. Automated checks cover terrain delivery, operator promotion and reconnects, first-join form responses and resource pack transfer. These checks cannot confirm how a game app renders the terrain, forms or packs, or how smoothly it runs.

Packet observers see the shared packet layout before per-client encoding. Plugins that need the negotiated Bedrock version should use the numeric protocol field. Older plugin version enums report `Unknown` for 2259.

## Gameplay and data

The full pack includes the Java 26.4 additions (28 items, including 25 blocks, plus the frostbite and ice ball entities). Bedrock 1.26.70 receives the new block states and creative entries. Bedrock 1.26.63 uses older block appearances. Java 26.4 receives the new IDs on a direct connection. Clients routed through a 777 backend and direct 26.3 clients receive older equivalents for the new blocks, items and entities.

Frostbite has zombie movement, ranged ice ball attacks and a three-second Freezing effect on melee hits. Ice ball damage depends on impact speed. A 1.26.63 observer sees a zombie and snowballs. Held and dropped items use the receiving player's registry, including when the player starts tracking an existing entity.

Block placement and mining use the 26.4 tags for walls, stairs, slabs and tools. The server keeps a separate 26.3 tag list for older Java clients.

The full pack adds 21 crafting patterns and 31 stonecutter choices. Bedrock 1.26.70 also receives six Freezing mixes. A partial pack must enable both the ingredient and the result for a new recipe to appear. Older clients keep their existing crafting catalogue. Double slabs drop two items and brittle ice needs Silk Touch. World datapacks can override the built-in loot tables for the new blocks and Frostbite.

In the source build, each Bedrock version receives its own item registry and creative catalogue. A 1.26.63 client sees the earlier block definitions for icicles and ice crystals. The newer double slabs and freezing potion variants stay out of its creative list. Scaffolding uses version-specific block states in chunks, updates and inventory icons. Switching clients preserves the server's item IDs.

Freezing uses the same server-side effect for both editions. Brew ice balls
with awkward potions for 45 seconds of Freezing or add redstone to extend
it to 90 seconds. Bedrock 1.26.70 and Java 26.4 receive the native effect.
On earlier clients the bottle or tipped arrow looks like Slowness and the
Freezing icon is omitted. The stored item and freezing damage stay the same.

[Sculith Vanilla](../packs/sculith-vanilla/README.md) is an optional server-side `.scpack`. With `vanilla-modules=all` the current 163 entity types and 1,686 item IDs are available to the engine. Select individual modules for a smaller server. The catalogue includes internal IDs and does not measure implemented or tested behavior. Optional rules cover snowball knockback and mob immunity to freezing, poison and weakness. The tables below describe engine capabilities with the relevant content enabled.

Saves follow each edition's profile UUID by default, even when the Microsoft account or display name is the same. On a server with direct authentication, both players can opt into [one shared save](player-links.md). The server keeps permissions and profile UUIDs separate. Using the shared save requires signing out of the other edition.

| Area | Bedrock | Java | Current Status |
| --- | --- | --- | --- |
| Joining, movement, building | Supported | Supported | Both editions join the same world and synchronize movement and block edits. |
| World clocks and rules | Shared | Shared | Named worlds keep independent deadlines, time, weather, and game rules across transfers and reconnects. |
| Ticking areas | Shared | Shared | Operators manage persistent areas with `/tickingarea`. Both editions suggest the current world's area names for `remove` and `preload`. Changes are saved by autosave, world unload, and clean shutdown. |
| Region execution | Partial | Partial | Active regions advance eligible block, fluid, entity, and player work on their own deadlines; complex mob AI and selected interactions run in world phases. |
| Gameplay rules | Partial | Partial | Bedrock-first rules cover natural healing, melee combat, potions, status effects, and equipment; additional mob AI and vanilla edge cases remain incremental. |
| Interaction reach | Shared | Shared | Both editions use Java's default reach. Survival defaults to 4.5 blocks for blocks and 3.0 for entities. Creative defaults to 5.0 for both. The server measures from the player's eyes to the target's bounding box. It allows one additional block for ordinary use, mining, and melee packets, and three for entity picking. |
| Attacks on removed entities | Ignored | Ignored | A delayed attack against an entity that has left the world is discarded and the player stays connected. |
| Survival death drops | Shared | Shared | The world's `keep_inventory` rule controls carried items, armor, off-hand equipment, and experience. With the rule off, eligible items and 7 XP per level, capped at 100 XP, drop on death. |
| Rejoining after death | Automatic in survival | Manual | Bedrock resumes the saved death in non-hardcore games once joining finishes. Both editions resolve the personal spawn in its recorded world. |
| Saved spawn facing | Shared | Shared | Both editions restore yaw and pitch at the saved personal spawn. The server reads Java 26.3 rotation fields and older horizontal angles. Pitch is limited to −90° through 90°. Older saves without pitch and position-only spawn setters use 0°. |
| Advancement progress | Shared | Shared | With advancement saving enabled, progress is stored by player UUID after logout and restored on reconnect or restart. |
| Command completion | Supported | Supported | Both editions receive permitted commands. Bedrock advertises complete lists for supported registries, refreshes pack entries after reload, suggests saved score holders from the player's current world, and offers every built-in advancement criterion, `/execute align` axis combination, and named color for `/team` and `/waypoint`. Java resolves nested suggestions in the command's target world and offers criteria for the selected advancement. |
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

### Regional ground navigation

Owners can plan a pending ground route or retry a delayed replan for cows,
pigs, sheep, chickens, mooshrooms, wolves, cats and iron golems. Only the first
three can also use the existing regional travel path. Goal selection and other
AI callbacks still run in world phases. A region examines at most 64 entries
and attempts at most four navigators per step, continuing at its saved cursor.
Unloaded or foreign terrain, revisions, owner changes, pending world updates
and conflicting actor access leave work for a later or ordinary world step.
No navigation job loads chunks or uses the distant terrain cache.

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

- **Native Rust plugins**: Build against the deployed server revision. Code that uses `net::java::pending::PendingConnection::close_token` directly now receives `net::ConnectionClose`. Clones share `cancel`, `cancelled` and `is_cancelled`. Child tokens are unavailable. This change is internal to the Rust server and leaves the Wasm interface unchanged.
- **Wasm plugins**: SDK bindings use `sculith:plugin@0.1.0` and `sculith:plugin@0.2.0`. Existing binaries built with the previous package namespace continue to load. Both versions read the player's saved personal spawn through `get-respawn-location`. `set-respawn-location` records a forced spawn in the player's current world and persists it with player data. Stable v0.1 exposes shared forms, sounds, models, and packet events. Experimental v0.2 (`--features plugin-v0_2`) adds typed decoders for implemented Bedrock protocol 2225 packets. See [Packet Events](packets.md) and [Shared Resources](resources.md).

## Terrain Diagnostics

Set `RUST_LOG=info,sculith::terrain=trace` to inspect shared chunk loading, generation timings, cache hits, Bedrock transport credit wait times, and pre-compression payload bytes.

## Tick Diagnostics

Use `/tps` in game to see how many ticks your world completed over the last
second. MSPT measures server work. Use `/tps true` to keep both values on
your action bar and `/tps false` to hide them. Check frame rate in the game
client when investigating visible stutter.

A separate watchdog observes completed main-loop ticks every second. It logs
one warning when there has been no progress for the larger of 10 seconds or
12 configured tick periods. Recovery is logged after two observations of
renewed progress. Normal freeze still processes the main loop and is not an
excuse to hide a stalled ticker. The watchdog does not stop, restart or save
the server. It cannot prove all independent worlds, plugins or storage are
healthy.

If the existing management WebSocket is enabled, an authenticated JSON-RPC
client can run `sculith:server/tick_health` with no parameters. This is
separate from the vanilla `minecraft:server/status` method. The response
state is `starting`, `healthy`, `stalled`, `recovering`, `stopping`, or
`unavailable`. When a fresh watchdog snapshot exists, the response also
includes `completedTicks`, `withoutProgressMs` and `stallThresholdMs`.
An unavailable snapshot is not evidence that the ticker is healthy.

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
batches can publish concurrently. Field four in the `meta` row counts
rejected records. A nonzero count invalidates the run. Repeat long
measurements as separate runs to keep each capture within capacity.

Set `SCULITH_BENCH_ENTITY_PHASES_OUTPUT` to a new path to also record detailed
entity timings. Match the rows by world UUID and tick. The elapsed times are
in nanoseconds for entity selection, regional assignment, island planning,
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

### Optional vanilla simulation limits

Mob AI is enabled by default. In `server.properties`, set
`engine.vanilla.mob_ai.enabled=false` to disable mob AI across the server,
or keep it enabled and set an exact mob name such as
`engine.vanilla.mob_ai.zombie=false` to disable only that type. The legacy
TOML table is `[vanilla.mob_ai]`. The global false setting takes precedence
over all individual switches. Unknown names and conflicting aliases are
errors, not silently ignored. The policy takes effect after restart.

The operator policy is separate from an entity's saved vanilla `NoAI` bit.
The server resolves types at startup, skips generic goal registration for
disabled mobs, and checks a cached flag through the ordinary AI guards.
It does not disable entity spawning, mechanics outside the existing AI
guards, block simulation, or world saving. Per-species custom tick paths
still need end-to-end compatibility coverage.

Natural weather also defaults on. Set `engine.vanilla.weather.enabled=false` or
disable individual leaves: `engine.vanilla.weather.cycle=false`,
`engine.vanilla.weather.lightning=false`, or
`engine.vanilla.weather.precipitation=false`. The legacy TOML section is
`[vanilla.weather]`. A disabled parent overrides every leaf. These options
take effect after restart and do not replace the world weather gamerule.
The cycle switch pauses automatic timers, and the other switches skip natural
lightning or precipitation block effects. With both effects off no chunk
weather loop is scheduled. Current conditions, client weather updates, saved
weather data, and manual commands remain available.

Passive block trampling defaults on. Use `engine.vanilla.block_trampling.*`
(legacy `[vanilla.block_trampling]`) to turn off both effects with `enabled`,
or `farmland` and `turtle_eggs` separately. Fall damage, deliberate mining,
egg hatching, farmland hydration, and existing mob griefing/spawn-protection
rules are unchanged. The setting takes effect at startup.

Dropped item merging and experience-orb attraction default on. Set
`engine.vanilla.dropped_entities.enabled=false` to disable both, or
`engine.vanilla.dropped_entities.item_merge=false` and
`engine.vanilla.dropped_entities.experience_attraction=false` separately
(legacy TOML: `[vanilla.dropped_entities]`). Merge searches and attraction
updates are skipped when disabled. Drops and orbs still spawn, move, expire,
and can be picked up by contact. The settings apply at startup and do not
change entity save data.

Random block and fluid ticks default on. Under `engine.vanilla.random_ticks.*`
(legacy `[vanilla.random_ticks]`), `enabled = false` skips random sampling
entirely; `blocks` and `fluids` separately control the two callback sources.
This is a startup setting and does not rewrite the world’s random tick speed
gamerule. Scheduled block and fluid ticks, direct interactions, and separately
configured weather effects keep their usual behavior.

Natural mob spawning defaults on. Under `engine.vanilla.natural_spawn.*`
(legacy `[vanilla.natural_spawn]`), use the `enabled` master switch or
`ambient`, `chunk_generation`, `phantom`, `cat`, `village_siege`, and
`wandering_trader` independently. Turning ambient spawning off skips the
per-tick spawn-cap rebuild and ordinary chunk spawning. Chunk generation
still builds terrain and structures when its biome-mob leaf is off.
Player summoning, spawners, structure entities, and entity loading remain
available; the policy does not erase existing mobs or replace gamerules.
Changes take effect after restart.
