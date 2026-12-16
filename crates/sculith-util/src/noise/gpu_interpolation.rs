use super::{
    interpolation::{DensityReadbackError, verify_density_readback},
    volume::DensityVolume,
};

/// An experimental Vulkan compute kernel. It is not loaded by normal worldgen.
pub const DENSITY_COMPUTE_GLSL: &str = include_str!("../../shaders/density_interpolation.comp");

const CELL_WORDS: usize = 16;
/// Number of X invocations in each compute workgroup.
pub const DENSITY_WORKGROUP_SIZE: u32 = 64;
/// Initialize a shadow readback to quiet NaNs to expose skipped writes.
pub const DENSITY_UNWRITTEN_BITS: u32 = f32::NAN.to_bits();

#[derive(Debug, PartialEq, Eq)]
pub enum DensityBatchError {
    UnsupportedShape,
    WrongCornerCount { expected: usize, actual: usize },
    NonFiniteCorner,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DensityProbeError<E> {
    Dispatch(E),
    Parity(DensityReadbackError),
}

/// Bounded, disjoint dispatch for the shader's dense 16×512×16 maximum.
pub struct DensityGpuBatch {
    volume: DensityVolume,
    constants: [u32; 5],
    cell_words: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Axis {
    // Offset into the first globally aligned cell, always nonnegative.
    skip: u32,
    width: u32,
    step: u32,
}

impl Axis {
    const fn new(min: i32, width: usize, step: u32) -> Self {
        Self {
            skip: min.rem_euclid(step as i32) as u32,
            width: width as u32,
            step,
        }
    }

    const fn cells(self) -> u32 {
        (self.width + self.skip).div_ceil(self.step)
    }

    // Start within the output, offset within the original cell, clipped length.
    fn clip(self, cell: u32) -> (u32, u32, u32) {
        let cell_base = cell * self.step;
        let first = cell_base.max(self.skip);
        let last = (cell_base + self.step).min(self.width + self.skip);
        (first - self.skip, first - cell_base, last - first)
    }
}

impl DensityGpuBatch {
    /// Pack CPU-sampled corners in Z, X, Y cell order (Y fastest).
    ///
    /// Only block-step windows and 4/8 block cell sizes are supported.
    /// Each input cell must contain eight finite corners in CPU XYZ order.
    pub fn prepare(
        volume: DensityVolume,
        size_xz: u32,
        size_y: u32,
        corners: &[[f32; 8]],
    ) -> Result<Self, DensityBatchError> {
        if !volume.is_block_step()
            || !matches!(size_xz, 4 | 8)
            || !matches!(size_y, 4 | 8)
            || ![
                (volume.min_block_x, volume.size_x, 16),
                (volume.min_block_y, volume.size_y, 512),
                (volume.min_block_z, volume.size_z, 16),
            ]
            .into_iter()
            .all(|(min, size, limit)| {
                (1..=limit).contains(&size) && min.checked_add((size - 1) as i32).is_some()
            })
        {
            return Err(DensityBatchError::UnsupportedShape);
        }

        let x_axis = Axis::new(volume.min_block_x, volume.size_x, size_xz);
        let y_axis = Axis::new(volume.min_block_y, volume.size_y, size_y);
        let z_axis = Axis::new(volume.min_block_z, volume.size_z, size_xz);
        let cells = x_axis.cells() * y_axis.cells() * z_axis.cells();
        if corners.len() != cells as usize {
            return Err(DensityBatchError::WrongCornerCount {
                expected: cells as usize,
                actual: corners.len(),
            });
        }
        if corners.iter().flatten().any(|v| !v.is_finite()) {
            return Err(DensityBatchError::NonFiniteCorner);
        }

        let mut cell_words = Vec::with_capacity(CELL_WORDS * cells as usize);
        let mut input = corners.iter();
        for z in 0..z_axis.cells() {
            let (out_z, z0, len_z) = z_axis.clip(z);
            for x in 0..x_axis.cells() {
                let (out_x, x0, len_x) = x_axis.clip(x);
                for y in 0..y_axis.cells() {
                    let (out_y, y0, len_y) = y_axis.clip(y);
                    let base = (out_z * x_axis.width + out_x) * y_axis.width + out_y;
                    let Some(cell) = input.next() else {
                        return Err(DensityBatchError::WrongCornerCount {
                            expected: cells as usize,
                            actual: corners.len(),
                        });
                    };
                    cell_words.extend([base, x0, y0, z0, len_x, len_y, len_z, 0]);
                    cell_words.extend(cell.map(f32::to_bits));
                }
            }
        }
        Ok(Self {
            volume,
            constants: [
                x_axis.width,
                y_axis.width,
                cells,
                (1.0 / size_xz as f32).to_bits(),
                (1.0 / size_y as f32).to_bits(),
            ],
            cell_words,
        })
    }

    /// Push constant words: X size, Y size, X workgroup count, and inverse size bits (XZ, Y).
    #[must_use]
    pub const fn constants(&self) -> [u32; 5] {
        self.constants
    }

    /// Read-only storage buffer, descriptor set 0, binding 0.
    #[must_use]
    pub fn cell_words(&self) -> &[u32] {
        &self.cell_words
    }

    /// Word count for the output storage buffer, descriptor set 0, binding 1.
    #[must_use]
    pub const fn output_words(&self) -> usize {
        self.volume.size()
    }

    /// Run a developer-supplied dispatch in shadow mode.
    ///
    /// A failed dispatch or disagreement cannot publish candidate bits: the
    /// borrowed CPU result remains authoritative, even on success. This does
    /// not load a device or expose any production activation switch.
    pub fn probe<E>(
        &self,
        cpu: &[f32],
        dispatch: impl FnOnce(&Self) -> Result<Vec<u32>, E>,
    ) -> Result<(), DensityProbeError<E>> {
        let candidate = dispatch(self).map_err(DensityProbeError::Dispatch)?;
        verify_density_readback(&self.volume, cpu, &candidate).map_err(DensityProbeError::Parity)
    }
}

#[cfg(test)]
mod tests {
    use crate::noise::interpolation::CellInterpolator;

    use super::*;

    #[test]
    fn dispatch_buffers_cover_clipped_cells_once_and_match_cpu_bits()
    -> Result<(), DensityBatchError> {
        let window = DensityVolume::with_block_step(5, 7, 6, -15, -63, -1);
        let corners: Vec<[f32; 8]> = (0..12)
            .map(|cell| {
                std::array::from_fn(|corner| {
                    let bits = (cell * 747 + corner * 771 + 873) & 1023;
                    (bits as f32 - 512.0) / 317.0
                })
            })
            .collect();
        let batch = DensityGpuBatch::prepare(window, 4, 4, &corners)?;
        let constants = batch.constants();
        assert_eq!(constants, [5, 7, 12, 0.25f32.to_bits(), 0.25f32.to_bits()]);
        assert_eq!(&batch.cell_words()[..8], &[0, 1, 1, 3, 3, 3, 1, 0]);
        assert_eq!(batch.output_words(), 210);

        let interpolate = CellInterpolator::new(4, 4);
        let mut cpu = vec![f32::NAN; window.size()];
        let mut index = 0;
        for z in [-3, 1, 5] {
            for x in [-1, 3] {
                for y in [-1, 3] {
                    interpolate.fill(&mut cpu, &window, [x, y, z], corners[index]);
                    index += 1;
                }
            }
        }

        // Decode and execute exactly the candidate's dispatch ABI on CPU.
        // This validates packing, clip bounds and index order without claiming a GPU run.
        let readback = emulate_dispatch(&batch);
        assert_eq!(batch.probe(&cpu, |_| Ok::<_, ()>(readback)), Ok(()));
        Ok(())
    }

    #[test]
    fn eight_by_eight_cells_fill_all_64_lanes_in_a_full_chunk() -> Result<(), DensityBatchError> {
        let volume = DensityVolume::with_block_step(16, 384, 16, -16, -64, 0);
        let corners = vec![[1.0; 8]; 192];
        let batch = DensityGpuBatch::prepare(volume, 8, 8, &corners)?;
        assert_eq!(batch.constants()[2], 192);
        let cpu = vec![1.0; volume.size()];
        assert_eq!(
            batch.probe(&cpu, |task| Ok::<_, ()>(emulate_dispatch(task))),
            Ok(())
        );
        Ok(())
    }

    #[test]
    fn wrong_driver_output_and_no_device_cannot_publish_candidate_bits()
    -> Result<(), DensityBatchError> {
        let volume = DensityVolume::with_block_step(1, 1, 1, 0, 0, 0);
        let batch = DensityGpuBatch::prepare(volume, 4, 8, &[[0.0; 8]])?;
        let cpu = [-0.0];
        assert_eq!(
            batch.probe(&cpu, |_| Err("no device")),
            Err(DensityProbeError::Dispatch("no device"))
        );
        assert_eq!(
            batch.probe(&cpu, |_| Ok::<_, ()>(vec![0])),
            Err(DensityProbeError::Parity(DensityReadbackError::Mismatch {
                block: [0, 0, 0],
                reference: 0x8000_0000,
                candidate: 0,
            })),
        );
        assert_eq!(cpu[0].to_bits(), 0x8000_0000);
        Ok(())
    }

    #[test]
    fn unsupported_sizes_wrong_lengths_and_nonfinite_corners_are_rejected() {
        let volume = DensityVolume::with_block_step(1, 1, 1, 0, 0, 0);
        assert!(matches!(
            DensityGpuBatch::prepare(
                DensityVolume {
                    size_y: usize::MAX,
                    ..volume
                },
                4,
                4,
                &[]
            ),
            Err(DensityBatchError::UnsupportedShape)
        ));
        assert!(matches!(
            DensityGpuBatch::prepare(
                DensityVolume {
                    size_x: 2,
                    min_block_x: i32::MAX,
                    ..volume
                },
                4,
                4,
                &[]
            ),
            Err(DensityBatchError::UnsupportedShape)
        ));
        assert!(matches!(
            DensityGpuBatch::prepare(volume, 0, 4, &[]),
            Err(DensityBatchError::UnsupportedShape)
        ));
        assert!(matches!(
            DensityGpuBatch::prepare(volume, 4, 4, &[]),
            Err(DensityBatchError::WrongCornerCount {
                expected: 1,
                actual: 0
            })
        ));
        assert!(matches!(
            DensityGpuBatch::prepare(volume, 4, 4, &[[f32::NAN; 8]]),
            Err(DensityBatchError::NonFiniteCorner)
        ));
    }

    fn emulate_dispatch(batch: &DensityGpuBatch) -> Vec<u32> {
        let [sx, sy, cells, inv_xz, inv_y] = batch.constants();
        let inv_xz = f32::from_bits(inv_xz);
        let inv_y = f32::from_bits(inv_y);
        let mut output = vec![f32::NAN.to_bits(); batch.output_words()];
        assert_eq!(batch.cell_words().len(), cells as usize * 16);
        for cell in batch.cell_words().as_chunks::<16>().0 {
            let [
                base,
                x0,
                y0,
                z0,
                len_x,
                len_y,
                len_z,
                _,
                c0,
                c1,
                c2,
                c3,
                c4,
                c5,
                c6,
                c7,
            ] = cell;
            let [c0, c1, c2, c3, c4, c5, c6, c7] =
                [c0, c1, c2, c3, c4, c5, c6, c7].map(|&bits| f32::from_bits(bits));
            let blend = |t, a, b| a + t * (b - a);
            for column in 0..len_x * len_z {
                let x = column % len_x;
                let z = column / len_x;
                let tx = (x0 + x) as f32 * inv_xz;
                let tz = (z0 + z) as f32 * inv_xz;
                let a = blend(tx, blend(tz, c0, c4), blend(tz, c1, c5));
                let b = blend(tx, blend(tz, c2, c6), blend(tz, c3, c7));
                let step = (b - a) * inv_y;
                let mut value = a + step * *y0 as f32;
                let first = base + (x + sx * z) * sy;
                for offset in 0..*len_y {
                    let slot = &mut output[(first + offset) as usize];
                    assert_eq!(*slot, f32::NAN.to_bits());
                    *slot = value.to_bits();
                    value += step;
                }
            }
        }
        output
    }
}
