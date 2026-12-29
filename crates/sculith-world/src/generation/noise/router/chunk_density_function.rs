use sculith_util::math::{block_box::BlockBox, vector3::Vector3};

use super::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, MutableChunkNoiseFunctionComponentImpl},
    density_function::{
        NoiseFunctionComponentRange,
        beardifier::{Beardifier, BeardifierJunction, BeardifierStructure},
    },
    density_volume::{DensityBuffer, DensityVolume},
};

pub struct ChunkNoiseFunctionBuilderOptions {
    pub beardifier_structures: Vec<BeardifierStructure>,
    pub beardifier_junctions: Vec<BeardifierJunction>,
    pub affected_box: Option<BlockBox>,
}

impl ChunkNoiseFunctionBuilderOptions {
    #[must_use]
    pub const fn new(
        beardifier_structures: Vec<BeardifierStructure>,
        beardifier_junctions: Vec<BeardifierJunction>,
        affected_box: Option<BlockBox>,
    ) -> Self {
        Self {
            beardifier_structures,
            beardifier_junctions,
            affected_box,
        }
    }
}

pub struct Cache {
    pub(crate) input_index: usize,
    volume: Option<DensityVolume>,
    buffer: Option<DensityBuffer>,
    value_key: Option<Vector3<i32>>,
    value: f32,
    min_value: f32,
    max_value: f32,
}

impl Cache {
    #[must_use]
    pub const fn new(input_index: usize, min_value: f32, max_value: f32) -> Self {
        Self {
            input_index,
            volume: None,
            buffer: None,
            value_key: None,
            value: 0.0,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for Cache {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl MutableChunkNoiseFunctionComponentImpl for Cache {
    fn sample(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        if self.value_key == Some(*pos) {
            return self.value;
        }
        if let (Some(volume), Some(buffer)) = (&self.volume, &self.buffer)
            && let Some(index) = volume.index_of_block(pos.x, pos.y, pos.z)
        {
            return buffer[index];
        }
        let value = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.value_key = Some(*pos);
        self.value = value;
        value
    }

    fn sample_volume(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if self.volume.as_ref() != Some(volume) || self.buffer.is_none() {
            self.buffer = None;
            let mut cached = DensityBuffer::acquire(volume);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_index],
                &mut cached,
                volume,
            );
            self.volume = Some(*volume);
            self.buffer = Some(cached);
        }
        if let Some(cached) = &self.buffer {
            buffer.copy_from_slice(cached);
        }
    }
}

pub struct Interpolated {
    pub(crate) input_index: usize,
    cell_size_xz: i32,
    cell_size_y: i32,
    min_value: f32,
    max_value: f32,
}

// The linear upscaler rounds both weighted endpoints before their sum.
// Rewriting this as a + t * (b - a) changes the result near density thresholds.
#[inline]
const fn weighted_linear(t: f32, a: f32, b: f32) -> f32 {
    (1.0 - t) * a + t * b
}

// Corner positions use block coordinates. Offsets and spans use the requested
// volume's sample indices, which can have different spacing on each axis.
struct LinearAxis {
    first_block: i32,
    corner_step: i32,
    corner_count: usize,
    cell_count: usize,
    first_offset: i32,
    span: i32,
    inv_span: f32,
}

impl LinearAxis {
    const fn plan(min: i32, count: usize, step: i32, cell_size: i32) -> Option<Self> {
        let offset = min.rem_euclid(cell_size);
        // For one sample, the supplied step has no effect on its position.
        if offset == 0 && (count == 1 || step % cell_size == 0) {
            return Some(Self {
                first_block: min,
                corner_step: if count == 1 { cell_size } else { step },
                corner_count: count,
                cell_count: count,
                first_offset: 0,
                span: 1,
                inv_span: 1.0,
            });
        }

        let step = if count == 1 { 1 } else { step };
        if cell_size % step != 0 || offset % step != 0 {
            return None;
        }
        let span = cell_size / step;
        let first_offset = -(offset / step);
        let last = count as i32 - 1 - first_offset;
        let cell_count = (last / span + 1) as usize;
        Some(Self {
            first_block: min - offset,
            corner_step: cell_size,
            corner_count: if last % span == 0 {
                cell_count
            } else {
                cell_count + 1
            },
            cell_count,
            first_offset,
            span,
            inv_span: 1.0 / span as f32,
        })
    }

    #[inline]
    fn bounds(&self, cell: usize, count: usize) -> (i32, i32, i32) {
        let origin = self.first_offset + cell as i32 * self.span;
        (
            origin,
            0.max(-origin),
            self.span.min(count as i32 - origin) - 1,
        )
    }

    #[inline]
    const fn blend(&self, offset: i32, a: f32, b: f32) -> f32 {
        if self.span == 1 {
            // Every sample on this axis coincides with a vertex.
            return a;
        }
        let weight = if (self.span as u32).is_power_of_two() {
            offset as f32 * self.inv_span
        } else {
            offset as f32 / self.span as f32
        };
        weighted_linear(weight, a, b)
    }
}

impl Interpolated {
    #[must_use]
    pub const fn new(
        input_index: usize,
        cell_size_xz: i32,
        cell_size_y: i32,
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            input_index,
            cell_size_xz,
            cell_size_y,
            min_value,
            max_value,
        }
    }

    fn axes(&self, volume: &DensityVolume) -> Option<[LinearAxis; 3]> {
        Some([
            LinearAxis::plan(
                volume.min_block_x,
                volume.size_x,
                volume.step_block_x,
                self.cell_size_xz,
            )?,
            LinearAxis::plan(
                volume.min_block_y,
                volume.size_y,
                volume.step_block_y,
                self.cell_size_y,
            )?,
            LinearAxis::plan(
                volume.min_block_z,
                volume.size_z,
                volume.step_block_z,
                self.cell_size_xz,
            )?,
        ])
    }

    fn sample_cells(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
        axes: &[LinearAxis; 3],
    ) {
        let [x, y, z] = axes;
        let cell_volume = DensityVolume::new(
            x.corner_count,
            y.corner_count,
            z.corner_count,
            x.first_block,
            y.first_block,
            z.first_block,
            x.corner_step,
            y.corner_step,
            z.corner_step,
        );
        let mut corners = DensityBuffer::acquire(&cell_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut corners,
            &cell_volume,
        );

        for cell_z in 0..z.cell_count {
            let next_z = (cell_z + 1).min(cell_volume.size_z - 1);
            for cell_x in 0..x.cell_count {
                let next_x = (cell_x + 1).min(cell_volume.size_x - 1);
                for cell_y in 0..y.cell_count {
                    let next_y = (cell_y + 1).min(cell_volume.size_y - 1);
                    let corner = |x: usize, y: usize, z: usize| {
                        corners[cell_volume.index_unchecked(x, y, z)]
                    };
                    Self::fill_cell(
                        buffer,
                        volume,
                        axes,
                        [cell_x, cell_y, cell_z],
                        [
                            corner(cell_x, cell_y, cell_z),
                            corner(next_x, cell_y, cell_z),
                            corner(cell_x, next_y, cell_z),
                            corner(next_x, next_y, cell_z),
                            corner(cell_x, cell_y, next_z),
                            corner(next_x, cell_y, next_z),
                            corner(cell_x, next_y, next_z),
                            corner(next_x, next_y, next_z),
                        ],
                    );
                }
            }
        }
    }

    fn fill_cell(
        buffer: &mut [f32],
        volume: &DensityVolume,
        [axis_x, axis_y, axis_z]: &[LinearAxis; 3],
        cell: [usize; 3],
        [v000, v100, v010, v110, v001, v101, v011, v111]: [f32; 8],
    ) {
        let (cell_out_x, x0, x1) = axis_x.bounds(cell[0], volume.size_x);
        let (cell_out_y, y0, y1) = axis_y.bounds(cell[1], volume.size_y);
        let (cell_out_z, z0, z1) = axis_z.bounds(cell[2], volume.size_z);
        let out_y = (cell_out_y + y0) as usize;

        for x in x0..=x1 {
            let out_x = (cell_out_x + x) as usize;
            let bottom_near = axis_x.blend(x, v000, v100);
            let bottom_far = axis_x.blend(x, v001, v101);

            // When Y is exactly on its grid, linear Z uses a slope.
            // If Z is also aligned, only the X reduction is needed.
            if axis_y.span == 1 {
                let slope = (bottom_far - bottom_near) * axis_z.inv_span;
                for z in z0..=z1 {
                    let out_z = (cell_out_z + z) as usize;
                    buffer[volume.index_unchecked(out_x, out_y, out_z)] = if axis_z.span == 1 {
                        bottom_near
                    } else {
                        bottom_near + slope * z as f32
                    };
                }
                continue;
            }

            let top_near = axis_x.blend(x, v010, v110);
            let top_far = axis_x.blend(x, v011, v111);
            for z in z0..=z1 {
                let out_z = (cell_out_z + z) as usize;
                let base = axis_z.blend(z, bottom_near, bottom_far);
                let top = axis_z.blend(z, top_near, top_far);
                let slope = (top - base) * axis_y.inv_span;
                let start = volume.index_unchecked(out_x, out_y, out_z);
                let column = &mut buffer[start..start + (y1 - y0 + 1) as usize];
                for (y, slot) in (y0..=y1).zip(column) {
                    // Each point is evaluated from the cell origin, including
                    // partial cells. Repeated addition would accumulate error.
                    *slot = base + slope * y as f32;
                }
            }
        }
    }
}

impl NoiseFunctionComponentRange for Interpolated {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl MutableChunkNoiseFunctionComponentImpl for Interpolated {
    fn sample(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let x_in_cell = pos.x.rem_euclid(self.cell_size_xz);
        let y_in_cell = pos.y.rem_euclid(self.cell_size_y);
        let z_in_cell = pos.z.rem_euclid(self.cell_size_xz);
        if x_in_cell == 0 && y_in_cell == 0 && z_in_cell == 0 {
            return ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.input_index],
                pos,
            );
        }
        let cell_volume = DensityVolume::new(
            2,
            2,
            2,
            pos.x - x_in_cell,
            pos.y - y_in_cell,
            pos.z - z_in_cell,
            self.cell_size_xz,
            self.cell_size_y,
            self.cell_size_xz,
        );
        let mut corners = DensityBuffer::acquire(&cell_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut corners,
            &cell_volume,
        );
        let corner = |x: usize, y: usize, z: usize| corners[cell_volume.index_unchecked(x, y, z)];
        let delta_x = x_in_cell as f32 / self.cell_size_xz as f32;
        let delta_y = y_in_cell as f32 / self.cell_size_y as f32;
        let delta_z = z_in_cell as f32 / self.cell_size_xz as f32;
        // Point samples reduce X first, then Z, and finally Y. Even changing
        // only the order of the axes can move the result by one f32 step.
        let layer = |y| {
            weighted_linear(
                delta_z,
                weighted_linear(delta_x, corner(0, y, 0), corner(1, y, 0)),
                weighted_linear(delta_x, corner(0, y, 1), corner(1, y, 1)),
            )
        };
        weighted_linear(delta_y, layer(0), layer(1))
    }

    fn sample_volume(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if let Some(axes) = self.axes(volume) {
            if axes.iter().all(|axis| axis.span == 1) {
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.input_index],
                    buffer,
                    volume,
                );
            } else {
                self.sample_cells(component_stack, buffer, volume, &axes);
            }
        } else {
            // An incompatible stride or offset requires a dense volume. A
            // unit step always has a valid plan, even for negative origins.
            let block_volume = DensityVolume::with_block_step(
                (volume.size_x - 1) * volume.step_block_x as usize + 1,
                (volume.size_y - 1) * volume.step_block_y as usize + 1,
                (volume.size_z - 1) * volume.step_block_z as usize + 1,
                volume.min_block_x,
                volume.min_block_y,
                volume.min_block_z,
            );
            let mut blocks = DensityBuffer::acquire(&block_volume);
            self.sample_volume(component_stack, &mut blocks, &block_volume);
            for z in 0..volume.size_z {
                for x in 0..volume.size_x {
                    for y in 0..volume.size_y {
                        buffer[volume.index_unchecked(x, y, z)] = blocks[block_volume
                            .index_unchecked(
                                x * volume.step_block_x as usize,
                                y * volume.step_block_y as usize,
                                z * volume.step_block_z as usize,
                            )];
                    }
                }
            }
        }
    }
}

pub enum ChunkSpecificNoiseFunctionComponent {
    Cache(Cache),
    Interpolated(Interpolated),
    Beardifier(Beardifier),
}

impl NoiseFunctionComponentRange for ChunkSpecificNoiseFunctionComponent {
    #[inline]
    fn min(&self) -> f32 {
        match self {
            Self::Cache(c) => c.min(),
            Self::Interpolated(i) => i.min(),
            Self::Beardifier(b) => b.min(),
        }
    }

    #[inline]
    fn max(&self) -> f32 {
        match self {
            Self::Cache(c) => c.max(),
            Self::Interpolated(i) => i.max(),
            Self::Beardifier(b) => b.max(),
        }
    }
}

impl MutableChunkNoiseFunctionComponentImpl for ChunkSpecificNoiseFunctionComponent {
    #[inline]
    fn sample(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        match self {
            Self::Cache(c) => c.sample(component_stack, pos),
            Self::Interpolated(i) => i.sample(component_stack, pos),
            Self::Beardifier(b) => b.sample(component_stack, pos),
        }
    }

    #[inline]
    fn sample_volume(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        match self {
            Self::Cache(c) => c.sample_volume(component_stack, buffer, volume),
            Self::Interpolated(i) => i.sample_volume(component_stack, buffer, volume),
            Self::Beardifier(b) => b.sample_volume(component_stack, buffer, volume),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::GlobalRandomConfig;
    use crate::generation::noise::router::{
        chunk_noise_router::ChunkNoiseRouter, proto_noise_router::ProtoNoiseRouters,
    };
    use sculith_data::noise_router::OVERWORLD_BASE_NOISE_ROUTER;

    #[test]
    fn overworld_scalar_upscaling_matches_26_4_1() {
        let config = GlobalRandomConfig::new(1, false);
        let routers = ProtoNoiseRouters::generate(&OVERWORLD_BASE_NOISE_ROUTER, &config);
        let options = ChunkNoiseFunctionBuilderOptions::new(Vec::new(), Vec::new(), None);
        let mut router = ChunkNoiseRouter::generate(&routers.noise, &options);
        // Uncached 26.4.1 point samples. Every axis is between grid vertices.
        let pos = Vector3::new(-42, -26, 53);
        assert_eq!(router.final_density(&pos).to_bits(), 0x3ce2_7afc);
        assert_eq!(router.vein_toggle(&pos).to_bits(), 0xbed0_43ee);
        assert_eq!(router.vein_ridged(&pos).to_bits(), 0xbe5e_957f);
        assert_eq!(router.vein_gap(&pos).to_bits(), 0xbe0a_e620);
    }

    // Synthetic endpoint pairs chosen to distinguish weighted sums, slopes,
    // and repeated addition after rounding each operation to f32.
    const CORNERS: [f32; 8] = [-0.716, 0.431, -0.394, 0.893, 0.819, -0.673, 0.287, -0.925];

    #[test]
    fn partial_cell_uses_independent_y_offsets() -> Result<(), &'static str> {
        let upscaler = Interpolated::new(0, 4, 8, -1.0, 1.0);
        let volume = DensityVolume::with_block_step(3, 6, 3, -3, -6, -3);
        let axes = upscaler
            .axes(&volume)
            .ok_or("unit step must be supported")?;
        let mut output = [f32::NAN; 54];
        Interpolated::fill_cell(&mut output, &volume, &axes, [0, 0, 0], CORNERS);
        assert!(output.iter().all(|value| value.is_finite()));
        let column: [u32; 6] = std::array::from_fn(|i| output[i].to_bits());
        assert_eq!(
            column,
            [
                0xbe30_8312,
                0xbe1d_0625,
                0xbe09_8937,
                0xbdec_1892,
                0xbdc5_1eb7,
                0xbd9e_24dc
            ],
        );
        assert_eq!(
            output[volume.index_unchecked(0, 5, 2)].to_bits(),
            0x3b09_3780
        );
        assert_eq!(
            output[volume.index_unchecked(2, 5, 2)].to_bits(),
            0xbe9d_1aa2
        );
        Ok(())
    }

    #[test]
    fn aligned_y_planes_use_z_slope() -> Result<(), &'static str> {
        let upscaler = Interpolated::new(0, 4, 8, -1.0, 1.0);
        for (count, step) in [(1, 3), (2, 16)] {
            let volume = DensityVolume::new(3, count, 3, -3, -8, -3, 1, step, 1);
            let axes = upscaler.axes(&volume).ok_or("aligned Y plane")?;
            assert_eq!(axes[1].corner_count, count);
            let mut output = vec![f32::NAN; volume.size()];
            for y in 0..count {
                Interpolated::fill_cell(&mut output, &volume, &axes, [0, y, 0], CORNERS);
                // Weighted Z would give 0xbe41_78d6 at this point.
                assert_eq!(
                    output[volume.index_unchecked(2, y, 2)].to_bits(),
                    0xbe41_78d5
                );
            }
            assert!(output.iter().all(|value| value.is_finite()));
        }
        Ok(())
    }

    #[test]
    fn stepped_volumes_preserve_samples_across_cell_boundaries() {
        let config = GlobalRandomConfig::new(1, false);
        let routers = ProtoNoiseRouters::generate(&OVERWORLD_BASE_NOISE_ROUTER, &config);
        let options = ChunkNoiseFunctionBuilderOptions::new(Vec::new(), Vec::new(), None);
        let mut router = ChunkNoiseRouter::generate(&routers.noise, &options);
        let upscaler = Interpolated::new(0, 4, 8, -1.0, 1.0);
        for (volume, dense, direct) in [
            // Reduced cell spans, with several samples on exact vertices.
            (
                DensityVolume::new(4, 5, 3, -10, -52, -6, 2, 4, 2),
                DensityVolume::with_block_step(7, 17, 5, -10, -52, -6),
                true,
            ),
            // A stride that does not divide the cell size.
            (
                DensityVolume::new(4, 5, 3, -11, -51, -5, 3, 5, 2),
                DensityVolume::with_block_step(10, 21, 5, -11, -51, -5),
                false,
            ),
            // Compatible strides but a misaligned origin.
            (
                DensityVolume::new(4, 5, 3, -11, -52, -6, 2, 4, 2),
                DensityVolume::with_block_step(7, 17, 5, -11, -52, -6),
                false,
            ),
        ] {
            assert_eq!(upscaler.axes(&volume).is_some(), direct);
            let mut expected = vec![f32::NAN; dense.size()];
            let mut actual = vec![f32::NAN; volume.size()];
            router.vein_toggle_volume(&mut expected, &dense);
            router.vein_toggle_volume(&mut actual, &volume);
            for z in 0..volume.size_z {
                for x in 0..volume.size_x {
                    for y in 0..volume.size_y {
                        let index = dense.index_unchecked(
                            x * volume.step_block_x as usize,
                            y * volume.step_block_y as usize,
                            z * volume.step_block_z as usize,
                        );
                        let sample = actual[volume.index_unchecked(x, y, z)];
                        assert!(sample.is_finite());
                        assert_eq!(
                            sample.to_bits(),
                            expected[index].to_bits(),
                            "{volume:?} at ({x}, {y}, {z})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn non_power_of_two_linear_weights_round_after_division() -> Result<(), &'static str> {
        let axis = LinearAxis::plan(-6, 6, 1, 6).ok_or("six-block cell")?;
        assert_eq!(axis.blend(5, 0.0, 1.0).to_bits(), 0x3f55_5555);
        Ok(())
    }
}
