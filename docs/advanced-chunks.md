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
- **Worldgen scratch memory:** each generation thread retains at most 8 MiB
  of idle density buffers in up to 128 slots. The pool reuses the smallest
  eligible allocation, evicts oldest idle scratch under pressure, and never
  caches a single allocation larger than its budget. This does not limit
  in-flight worldgen allocations, process RSS, or change generation results.
- **GPU generation probe:** an offline-compiled SPIR-V density shader has an
  [exact CPU readback parity contract](density-interpolation.md). It is not
  enabled as a generation backend. A real device run and an end-to-end
  measurement are necessary before changing the default CPU path.

Use the [stability gates](stability-025.md) and
[staging soak](staging-soak.md) separately from microbenchmarks.
