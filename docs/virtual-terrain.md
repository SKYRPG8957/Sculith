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

## Coordinates without a terrain cache

`ScheduledTransport::relocate` (or `VirtualObjects::relocate`) writes an
explicit XYZ position without a terrain sample. For continuous plugin-defined
movement, `route_spatial` stores an explicit XYZ destination, and
`tick_with_optional_terrain(None, tick, budget)` advances it by at most one
block per axis per issued step, even before any LOD cache exists. The regular
`tick` supports both route types; the grounded-profile poll is for surface
routes. An XYZ route does not perform collision checks. A **surface route**
still waits for a real cached height; a miss is not treated as flat terrain.
The journal persists the route, current position, and its single arrival
across restarts. Active native actors must still be updated by their owner.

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
position; a missing or unloaded chunk does not count as confirmation.
A lost writer flush requires reopening the journal before using it again. File operations run on a storage worker, not a world tick.

The generic hierarchical visibility planner is a CPU-only decision primitive.
Separately, Bedrock terrain selection replaces a distant 32-block footprint
with one tile only if all four child chunks are represented and their sampled
height spread is within the proxy error limit. Otherwise it keeps known
children outside the full-detail view.

Current scope: Rust core and immutable native API. A host/plugin still owns
scheduling and lease reconciliation. The live proximity query indexes local
horizontal positions and batches up to 32 candidates. On supported x86-64 CPUs
it uses AVX2 for batches of at least 16; smaller batches and other CPUs use
the exact scalar path. Query ordering, precision and caps are unchanged.
This is a CPU path, not a client or server performance guarantee. An
[offline save snapshot tool](world-snapshot.md) is available; coordinated live
checkpoints, GPU and installed-client tests remain separate gates. The replay
API supports recorded XYZ and grounded steps, including terrain misses,
ordered samples, and stable arrival IDs. It does not open chunks, record a live
server automatically, or dispatch recorded arrivals.
