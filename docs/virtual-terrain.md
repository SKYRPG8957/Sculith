# Read-only terrain for virtual game objects

The objective is one integrated feature: Sculith's saved/live LOD survey
publishes an immutable read view, and plugin-owned virtual transports may
consume the same view without asking a world to open a chunk. The published
surface is a coarse estimate, not a block, material exposure, or collision
guarantee. Misses and stale snapshots fail closed for ground-dependent movement.

- Capture a `VirtualTerrainFrame` from the object’s owning world. Reuse it
  per batch. It does not own an active chunk or perform disk I/O. For routes
  with no viewers, explicitly call `World::warm_cached_terrain_around` outside
  the tick path; only valid pre-existing Sculith `.tiles` digests can warm it.
  Do not call a loader or create chunk tickets on warm failure.
- `VirtualTransport` is scoped to the owning world. Its `VirtualObjects`
  registry checks revisions and issues a single lease when a matching live
  actor is attached. Virtual calculation is disabled while leased. Return
  the lease after the native actor is removed; if native creation failed,
  return it with the unchanged position.
- A ground step only takes one grid step per horizontal axis and uses the
  cached height. A cache miss leaves position and revision unchanged. This
  intentionally does not perform world AI, block collision, or pathfinding.
- Generate and refresh summaries in the existing LOD producer. Keep world/
  dimension/region keys independent. Do not introduce SQLite or change the
  storage engine without an I/O comparison on the same workload.

[Voxy](https://github.com/MCRcortex/voxy) is a design reference for separating
the LOD producer/consumer and arranging data by spatial sections. This code
does not use its source, assets, API, format, or database. No Distant
Horizons cache is read. See [Voxy's declared license](https://github.com/MCRcortex/voxy/blob/dev/src/main/resources/fabric.mod.json).

## Opt-in grounded motion

The previous one-cell-per-axis transport step remains unchanged by default.
For props or carts that should accelerate and reject sharp cached grades,
build a `GroundProfile` and use `VirtualTransport::step_grounded` or
`ScheduledTransport::tick_grounded`. Speed and acceleration are integer
1/256-block units per **issued step**, not per wall-clock second. Rise and
drop are separate block limits. A poll samples at most four cardinal cells
per issued ticket and never skips a missing intermediate cell. A known safe
prefix can advance before a miss or grade restriction; the result reports
both moved cells and any reason for delay. No movement on a miss means no
object change. Already materialized actors cannot use this path.

Grounded motion is still an estimate against Sculith's cached surface.
It does not check live collisions, walk around obstacles, move a native
actor, or open chunks. Fractional progress is saved beside virtual state
when using the worker journal. Existing idle/legacy checkpoints do not
require a conversion and the old calls do not opt into acceleration.

## Scheduling and restart

`ScheduledTransport` adds a per-world spatial lookup and deterministic
importance scheduling. A host poll consumes a bounded number of issued
tickets, never catches up by repeatedly stepping one object after a stall,
and excludes attached records. Cadence currently controls how often a
plugin-defined step occurs; this sample isn't a frame-rate-independent travel
simulation. The index is rebuilt from checkpoint positions after restart.

State and pending arrivals are committed together. Receipt IDs consist of
the stable configured namespace, object ID, and revision. Consumers must
apply an ID idempotently in durable storage before acknowledging delivery.
Recovery keeps an attached lease suspended until the host reconciles the
native representation. The host can enumerate durable leases and resume an
object only after confirming the native actor is gone and saving its final
position; a missing or unloaded chunk does not count as confirmation. A lost writer flush requires reopening the journal
before using it again. File operations run on a storage worker, not a world tick.

The generic hierarchical visibility planner is a CPU-only decision primitive.
Bedrock [distant terrain](../examples/distant-terrain/README.ko.md) draws
8-block surface patches outside the published full-detail view. A 16-block
tile requires four known patches of the same material within one block of
the selected surface height. A 32-block tile requires all sixteen patches
of the same material within two blocks of the selected height. Missing or
mixed patches keep their smaller known surfaces. The display limits
(12, 20 or 32 tiles per client) and the survey format are unchanged.

When several tiles are at similar distances, the server favors different
directions for the three tile sizes in each quadrant. It never fills gaps
with unsurveyed terrain.

The published chunk circle always takes precedence. To keep the horizon
steady while walking across a chunk corner, the server ranks tiles from
a point on an eight-block grid. The point stays in place until the player
moves six blocks away along either axis. At a shared edge, the server
prefers tiles that stay clear of either full-detail view within one extra
chunk of the boundary. It can still show a lone surveyed patch right
beside the player’s published view.

Current scope: Rust core and immutable native API. A host/plugin still owns
scheduling and lease reconciliation. An optional AVX2/scalar batch radius primitive exists, but is not selected by
the live scheduler and is not a performance claim. An [offline save snapshot tool](world-snapshot.md)
is available; coordinated live checkpoints, GPU and installed-client tests
remain separate gates. `sculith_util::virtual_replay` can reproduce the basic
movement state and revisions from explicit operations and terrain samples,
including cache misses, without accessing a world.
