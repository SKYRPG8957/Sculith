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

## Compile-only Vulkan candidate

The opt-in [GLSL compute shader](../crates/sculith-util/shaders/density_interpolation.comp)
and [Rust batch ABI](../crates/sculith-util/src/noise/gpu_interpolation.rs) are
available for backend experiments. No Vulkan dependency, driver loading,
runtime configuration knob or GPU path is added to the server.

With the shaderc C library installed, compile and inspect the generated binary:

```sh
python3 tools/worldgen/compile_density_shader.py /tmp/sculith-density.spv
python3 -m unittest discover -s tools/worldgen -p 'test_compile_density_shader.py'
```

`DensityGpuBatch::prepare` restricts the first candidate to block-step windows
of at most 16×512×16 and cell sizes of 4 or 8. Supply eight CPU-sampled f32
corners per cell, enumerating globally aligned cells intersecting the window in
Z, X, Y order. Each cell supplies the same adjacent-edge corner clamping as the
CPU router, not independent noise or structure input.

Upload `cell_words()` to descriptor set 0 binding 0 as input `uint` words and
initialize binding 1 to `output_words()` quiet-NaN words
(`DENSITY_UNWRITTEN_BITS`). The five `constants()` words occupy push constant
offsets 0, 4, 8, 12, 16. Dispatch `(constants()[2], 1, 1)` workgroups; each group
owns one cell and only writes its disjoint output columns. Synchronize compute
writes before reading back. `probe` compares the complete readback to the CPU
slice and only returns a status, never a publishable candidate buffer.

The compile tool verifies bindings, push constant offsets, group size, and
SPIR-V `NoContraction` coverage for every used floating add, subtract, and
multiply. That alone cannot guarantee a driver preserves signed zero,
subnormals or rounding. No device execution or acceleration is asserted;
keep the production CPU fallback even if a shadow probe succeeds.

## Repeated developer probe

Where a Vulkan compute device and shaderc are installed:

```sh
cargo run --release --locked -p sculith-density-probe -- --repeat 10
```

The probe checks all six windows against the CPU on every repetition. Each
window reports its first dispatch and the median and maximum of subsequent
dispatches. Time includes host buffer handling, submission, waiting,
readback, and exact CPU comparison, but not shader compilation, pipeline
setup, or CPU fixture generation. This is neither GPU-kernel timing nor a
world-generation speed comparison. Use `--software` explicitly to exercise a
CPU-backed Vulkan driver without claiming GPU acceleration. The dedicated
software test also requires a system Vulkan loader exposing only a CPU ICD.
