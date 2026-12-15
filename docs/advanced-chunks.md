# Chunk engine: reuse the scheduler, verify the changes

The engine already owns chunk tickets and staged generation in
[`chunk_system/schedule.rs`](../crates/sculith-world/src/chunk_system/schedule.rs).
Its generation pool uses Rayon, while the asynchronous file workers use
Tokio. This is not a claim of compatibility with any external mod or equal
throughput. Use the same world, worker budget, binary and client protocol
mix to compare performance.

- **Prediction:** delivery may prefer the direction of recent adjacent
  movement only among equally distant existing terrain requests. A jump
  clears the hint. This is not unseen terrain prefetch or a new ticket
  source. A path outside the current demand must not make packets,
  entity availability, simulation range, or generation guarantees.
- **Event-driven simulation:** stationary, completed opt-in virtual objects
  can park and wake on a route, position edit, or plugin event. An optional
  adaptive cadence uses plugin-supplied distance and pressure; it never lowers
  an explicitly high-priority object or wakes a native lease or parked object.
  Keep active native actors, unresolved terrain and authoritative game rules
  independent.
- **Shared memory:** identical immutable encoded Bedrock section bytes may
  share a bounded allocation, without changing their wire hashes. This is not
  sharing decoded or mutable chunk palettes across worlds.
- **Copy-on-write and incremental saves:** the Linux offline utilities
  use the existing storage exclusion. Reflinks are only reported when the
  filesystem accepts the clone operation; explicit full-copy fallback is
  not CoW. Deltas use a verified base, do not overwrite it, and produce a
  new destination. Neither covers a running world checkpoint.
- **GPU generation groundwork, CPU only:** chunk density interpolation now
  shares its existing CPU kernel with a [bounded readback parity contract](density-interpolation.md).
  This cannot use a GPU or change how any chunk is generated.

Use the [stability gates](stability-025.md) and
[staging soak](staging-soak.md) separately from microbenchmarks.
