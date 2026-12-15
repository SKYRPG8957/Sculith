# Terrain interpolation backend boundary

Sculith does not run GPU terrain generation. The CPU remains authoritative and
neither a GPU nor a new driver or library is needed.

The first candidate for offload is **bulk interpolation of sampled density
cell corners**, not the complete noise stage. In
`Interpolated::sample_with_block_step` the CPU samples the corner grid, resolves
chunk-edge/cropped-cell bounds, and calls `CellInterpolator::fill`. Each cell
writes one disjoint part of the output volume. Corner sampling, structure
adaptation, aquifers, block placement, biomes and saves are unchanged.

A future backend would need to batch enough cells to offset dispatch and
readback, and reproduce the existing kernel literally:

- Corner order is `000, 100, 010, 110, 001, 101, 011, 111` in XYZ. Output
  order has Y contiguous, then X, then Z. Retain clipped cell ranges at
  negative coordinates and chunk boundaries.
- Blend Z before X using separate f32 subtraction, multiplication and
  addition with a rounded inverse cell size. For each vertical span,
  calculate `step = (end - start) * inverse_y` and start at
  `start + step * clipped_y`; then repeatedly add `step`. Direct evaluation
  at each Y, FMA, fast math, or flushing subnormals can change bits.
- For a test or shadow pass, use `verify_density_readback` against a
  CPU-populated block-step window. It bounds comparisons to 131,072 samples,
  checks both lengths, refuses non-finite values, and reports the first
  mismatching world coordinate and bit patterns (including signed zero).

The check does not prove compatibility outside the tested windows. Keep
candidate results out of saved/generated worlds until representative seeds,
dimensions, custom settings, adjacent chunks and the existing full
[stage fixtures](../crates/sculith-world/src/generation/proto_chunk_test)
pass on the intended driver and hardware. Measure upload, queue time, kernel,
readback and full CPU generation latency separately at the same worker
budget. Absence of a device, unsupported semantics, errors or discrepancies
must leave the CPU path intact. Do not enable a backend from synthetic tests
alone.
