use sculith_util::{
    math::{block_box::BlockBox, lerp, vector3::Vector3},
    noise::interpolation::CellInterpolator,
};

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
    cell_interpolator: CellInterpolator,
    min_value: f32,
    max_value: f32,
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
            cell_interpolator: CellInterpolator::new(cell_size_xz, cell_size_y),
            min_value,
            max_value,
        }
    }

    const fn is_cell_aligned(&self, volume: &DensityVolume) -> bool {
        let cell_size_xz = self.cell_interpolator.size_xz();
        let cell_size_y = self.cell_interpolator.size_y();
        (volume.step_block_x == cell_size_xz || volume.size_x == 1)
            && (volume.step_block_y == cell_size_y || volume.size_y == 1)
            && (volume.step_block_z == cell_size_xz || volume.size_z == 1)
            && volume.min_block_x.rem_euclid(cell_size_xz) == 0
            && volume.min_block_y.rem_euclid(cell_size_y) == 0
            && volume.min_block_z.rem_euclid(cell_size_xz) == 0
    }

    fn sample_with_block_step(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let cell_size_xz = self.cell_interpolator.size_xz();
        let cell_size_y = self.cell_interpolator.size_y();
        let min_cell_x = volume.min_block_x.div_euclid(cell_size_xz);
        let min_cell_y = volume.min_block_y.div_euclid(cell_size_y);
        let min_cell_z = volume.min_block_z.div_euclid(cell_size_xz);
        let max_block_x = volume.max_block_x();
        let max_block_y = volume.max_block_y();
        let max_block_z = volume.max_block_z();
        let cell_count_x = (max_block_x.div_euclid(cell_size_xz) - min_cell_x + 1) as usize;
        let cell_count_y = (max_block_y.div_euclid(cell_size_y) - min_cell_y + 1) as usize;
        let cell_count_z = (max_block_z.div_euclid(cell_size_xz) - min_cell_z + 1) as usize;
        let corner_count = |count: usize, max_block: i32, cell_size: i32| {
            if max_block.rem_euclid(cell_size) == 0 {
                count
            } else {
                count + 1
            }
        };
        let cell_volume = DensityVolume::new(
            corner_count(cell_count_x, max_block_x, cell_size_xz),
            corner_count(cell_count_y, max_block_y, cell_size_y),
            corner_count(cell_count_z, max_block_z, cell_size_xz),
            min_cell_x * cell_size_xz,
            min_cell_y * cell_size_y,
            min_cell_z * cell_size_xz,
            cell_size_xz,
            cell_size_y,
            cell_size_xz,
        );
        let mut corners = DensityBuffer::acquire(&cell_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut corners,
            &cell_volume,
        );

        for cell_z in 0..cell_count_z {
            let next_z = (cell_z + 1).min(cell_volume.size_z - 1);
            for cell_x in 0..cell_count_x {
                let next_x = (cell_x + 1).min(cell_volume.size_x - 1);
                for cell_y in 0..cell_count_y {
                    let next_y = (cell_y + 1).min(cell_volume.size_y - 1);
                    let corner = |x: usize, y: usize, z: usize| {
                        corners[cell_volume.index_unchecked(x, y, z)]
                    };
                    self.cell_interpolator.fill(
                        buffer,
                        volume,
                        [
                            cell_volume.block_x(cell_x) - volume.min_block_x,
                            cell_volume.block_y(cell_y) - volume.min_block_y,
                            cell_volume.block_z(cell_z) - volume.min_block_z,
                        ],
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
        let cell_size_xz = self.cell_interpolator.size_xz();
        let cell_size_y = self.cell_interpolator.size_y();
        let x_in_cell = pos.x.rem_euclid(cell_size_xz);
        let y_in_cell = pos.y.rem_euclid(cell_size_y);
        let z_in_cell = pos.z.rem_euclid(cell_size_xz);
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
            cell_size_xz,
            cell_size_y,
            cell_size_xz,
        );
        let mut corners = DensityBuffer::acquire(&cell_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut corners,
            &cell_volume,
        );
        let corner = |x: usize, y: usize, z: usize| corners[cell_volume.index_unchecked(x, y, z)];
        let delta_x = x_in_cell as f32 / cell_size_xz as f32;
        let delta_y = y_in_cell as f32 / cell_size_y as f32;
        let delta_z = z_in_cell as f32 / cell_size_xz as f32;
        lerp(
            delta_z,
            lerp(
                delta_y,
                lerp(delta_x, corner(0, 0, 0), corner(1, 0, 0)),
                lerp(delta_x, corner(0, 1, 0), corner(1, 1, 0)),
            ),
            lerp(
                delta_y,
                lerp(delta_x, corner(0, 0, 1), corner(1, 0, 1)),
                lerp(delta_x, corner(0, 1, 1), corner(1, 1, 1)),
            ),
        )
    }

    fn sample_volume(
        &mut self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if self.is_cell_aligned(volume) {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_index],
                buffer,
                volume,
            );
        } else if volume.is_block_step() {
            self.sample_with_block_step(component_stack, buffer, volume);
        } else {
            let block_volume = DensityVolume::with_block_step(
                volume.size_x * volume.step_block_x as usize,
                volume.size_y * volume.step_block_y as usize,
                volume.size_z * volume.step_block_z as usize,
                volume.min_block_x,
                volume.min_block_y,
                volume.min_block_z,
            );
            let mut blocks = DensityBuffer::acquire(&block_volume);
            self.sample_with_block_step(component_stack, &mut blocks, &block_volume);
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
