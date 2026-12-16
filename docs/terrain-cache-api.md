# Read-only distant terrain samples

The native Rust World API reads immutable summaries that the existing Sculith
Bedrock distant-terrain survey has already produced. It does not load or
generate chunks, read the region files, call a renderer or start a separate
worker. A query miss stays a miss. It does not read Distant Horizons or Voxy files,
declare compatibility with their formats, or add a plugin dependency.

```rust
use sculith_core::world::CachedTerrainDetail;

if let Some(snapshot) = world.cached_terrain_snapshot() {
    let nearby = snapshot.sample(block_x, block_z);
    let coarse = snapshot.sample_at(block_x, block_z, CachedTerrainDetail::Blocks32);
    // Use these optional, illustrative silhouettes to place preview objects.
    // Do not use the samples as collision, exact world height or block data.
}
```

- `World::cached_terrain_surface(x, z)` is the one-point shorthand.
- `sample` prefers an 8-block cell and falls back to 16 blocks. `sample_at`
  explicitly picks 8, 16 or 32 square blocks; the 32-block cell requires all
  four constituent summaries. An entry contains the grid-aligned block origin,
  side length, approximate top Y and visual material. Negative coordinates
  follow normal chunk alignment.
- The render-side survey normally publishes rows near eligible Bedrock viewers.
  Explicit warming can use valid summaries without viewers; see below. A
  cache-dependent preview should decline to place an object on a miss or choose
  an explicit fallback. Retained render handles do not follow world eviction.
- Use one snapshot for one rendering or planning batch, then release it.
  `age()` is time since publication, not the age of each cached row. A snapshot
  does not observe later chunk edits, and a newer snapshot is not a substitute
  for authoritative block queries.

## Optional producer load shedding

The Bedrock background survey samples rolling MSPT and the recent tick peak
about every 200 ms, relative to the configured tick period. It can reduce,
then pause, new optional terrain summaries under load or during tick sprints.
Recovery requires sustained headroom and passes through the reduced tier.
Existing visible-preview reconciliation, cached readers, explicit warm-ups,
and all authoritative world simulation remain outside this budget.

Per worker pass, all worlds share at most 32 region checks, 12 saved-chunk
decode steps and 12 loaded-chunk summaries. The reduced tier allows 8, 4 and
4 respectively; the paused tier allows none. Iteration rotates world order
to give each active world a chance at the shared quota. These are start
limits, not a deadline on an already running read or decode. Loaded-chunk
discovery still inspects the existing loaded map while sampling is enabled,
but the shortlist of candidates is limited by the remaining summary slots.

## Warm a previously surveyed area without viewers

Plugin host code may call
`world.warm_cached_terrain_around(block_x, block_z, radius_regions).await`.
Radius 0 checks one 512×512-block region; radius 1 checks at most nine. There is
one background warm-up slot per server. If it is occupied the call returns
`Busy` rather than queuing. The return value counts cached chunk rows, not
loaded chunks or complete terrain coverage.

The worker reads only Sculith's existing `sculith-lod/*.tiles`. It checks the
original region's file metadata before and after reading the summary; it never
opens or decodes the region's file. Missing, malformed, or stale summaries are
ignored. If no valid summary exists, the operation returns `NoCache` and clears
this world's previous warm slot. It never opens a live chunk as a fallback.

A successful warm-up replaces that world's prior warmed area for 60 seconds.
It stays available even when there are no render viewers; current rendered
samples take precedence, and an empty renderer publication does not erase
warmed rows. Unload removes the world slot; eight warmed worlds may be retained
per server, evicting the oldest when needed. Expired data is not used even by
read handles held past expiry. Original file changes after warm-up are not
polled on reads; the view is approximate until it expires or is warmed again.

[Voxy's upstream WorldEngine](https://github.com/MCRcortex/voxy/blob/dev/src/main/java/me/cortex/voxy/common/world/WorldEngine.java)
and [parent LOD updates](https://github.com/MCRcortex/voxy/blob/dev/src/main/java/me/cortex/voxy/common/world/WorldUpdater.java)
are architectural references: decouple the consumer from chunk ownership and
use detail tiers. Voxy's [metadata](https://github.com/MCRcortex/voxy/blob/dev/src/main/resources/fabric.mod.json)
declares All Rights Reserved. The implementation here uses only Sculith's
existing Rust survey and its own surface aggregation; no upstream code,
rendering pipeline, assets or storage format is used.

## Operator switches

The defaults leave the scenery worker, native cache API, and speculative
summary reads off. Set the desired keys in `server.properties` and restart:

```properties
engine.extensions.bedrock_distant_terrain=true
engine.extensions.cached_terrain_api=true
engine.extensions.terrain_summary_prefetch=true
```

The legacy TOML equivalents are the same key names under `[extensions]`.
Enable just the desired features. The scenery still requires Bedrock and
the matching required pack. The cache API remains independent: callers can
warm existing summaries with the scenery disabled, but cannot enable the
API or read via the world API when the operator has left it off.

## Experimental predicted summary cache (off by default)

Set `engine.extensions.terrain_summary_prefetch=true` before startup to opt in on a staging server
with packet-only Bedrock distant terrain already enabled. The optional
worker can pre-read a single existing `.tiles` digest near a measured
view's approaching region boundary, only when the adaptive survey budget
is healthy and normal survey/publish work has finished. There is one cache
slot across all worlds, at most one attempted read per two seconds, and a
four-second reuse limit. The digest is not published speculatively: it
enters the usual survey only after matching actual demand and validating
the saved source metadata again. A miss simply leaves the normal path intact.

This option does not open saved chunk payloads, generate chunks, create
tickets, send extra packet updates, or warm Java terrain. It is distinct
from the already-demanded directional chunk delivery ordering.
