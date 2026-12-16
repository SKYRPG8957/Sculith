use crate::math::lerp;

use super::volume::DensityVolume;

/// The current worldgen bulk interpolation kernel over CPU-sampled corners.
pub struct CellInterpolator {
    size_xz: i32,
    size_y: i32,
    inv_xz: f32,
    inv_y: f32,
}

impl CellInterpolator {
    #[must_use]
    pub const fn new(cell_size_xz: i32, cell_size_y: i32) -> Self {
        debug_assert!(cell_size_xz > 0 && cell_size_y > 0);
        Self {
            size_xz: cell_size_xz,
            size_y: cell_size_y,
            inv_xz: 1.0 / cell_size_xz as f32,
            inv_y: 1.0 / cell_size_y as f32,
        }
    }

    #[inline]
    #[must_use]
    pub const fn size_xz(&self) -> i32 {
        self.size_xz
    }

    #[inline]
    #[must_use]
    pub const fn size_y(&self) -> i32 {
        self.size_y
    }

    /// Write the part of a cell overlapping a trusted block-step output volume.
    ///
    /// The origin is relative to the volume. Corners are ordered 000, 100, 010,
    /// 110, 001, 101, 011, 111 (XYZ). The caller supplies a dimensioned
    /// output slice and an intersecting cell.
    #[inline]
    pub fn fill(
        &self,
        output: &mut [f32],
        volume: &DensityVolume,
        [cell_out_x, cell_out_y, cell_out_z]: [i32; 3],
        [v000, v100, v010, v110, v001, v101, v011, v111]: [f32; 8],
    ) {
        let x0 = 0.max(-cell_out_x);
        let y0 = 0.max(-cell_out_y);
        let z0 = 0.max(-cell_out_z);
        let x1 = self.size_xz.min(volume.size_x as i32 - cell_out_x) - 1;
        let y1 = self.size_y.min(volume.size_y as i32 - cell_out_y) - 1;
        let z1 = self.size_xz.min(volume.size_z as i32 - cell_out_z) - 1;

        for z in z0..=z1 {
            let alpha_z = z as f32 * self.inv_xz;
            let out_z = (cell_out_z + z) as usize;
            let v00 = lerp(alpha_z, v000, v001);
            let v01 = lerp(alpha_z, v010, v011);
            let v10 = lerp(alpha_z, v100, v101);
            let v11 = lerp(alpha_z, v110, v111);
            for x in x0..=x1 {
                let alpha_x = x as f32 * self.inv_xz;
                let out_x = (cell_out_x + x) as usize;
                let v_0 = lerp(alpha_x, v00, v10);
                let v_1 = lerp(alpha_x, v01, v11);
                let value_step = (v_1 - v_0) * self.inv_y;
                // Match shipped bulk sampling: Z then X, followed by rounded
                // Y additions. A fused MAD or direct per-voxel lerp is not equivalent.
                let mut value = v_0 + value_step * y0 as f32;
                let start = volume.index_unchecked(out_x, (cell_out_y + y0) as usize, out_z);
                for slot in &mut output[start..start + (y1 - y0 + 1) as usize] {
                    *slot = value;
                    value += value_step;
                }
            }
        }
    }
}

/// Diagnostic guard for one bounded, dense, block-step readback.
#[derive(Debug, PartialEq, Eq)]
pub enum DensityReadbackError {
    UnsupportedVolume,
    Length {
        expected: usize,
        reference: usize,
        candidate: usize,
    },
    NonFinite {
        block: [i32; 3],
    },
    Mismatch {
        block: [i32; 3],
        reference: u32,
        candidate: u32,
    },
}

/// Compare a candidate to the CPU result sample by sample.
///
/// Layout is Y fastest, then X, then Z. Candidate words are decoded IEEE-754
/// bits; no epsilon, signed-zero normalization, partial readback or non-finite
/// values are accepted.
///
/// This is for tests or a shadow validation pass. It replaces no production
/// samples and a successful check is not authorization to publish GPU terrain.
pub fn verify_density_readback(
    volume: &DensityVolume,
    reference: &[f32],
    candidate: &[u32],
) -> Result<(), DensityReadbackError> {
    const MAX_SAMPLES: usize = 16 * 512 * 16;
    let count = volume
        .size_x
        .checked_mul(volume.size_y)
        .and_then(|count| count.checked_mul(volume.size_z))
        .filter(|count| (1..=MAX_SAMPLES).contains(count))
        .ok_or(DensityReadbackError::UnsupportedVolume)?;
    if !volume.is_block_step()
        || [
            (volume.min_block_x, volume.size_x),
            (volume.min_block_y, volume.size_y),
            (volume.min_block_z, volume.size_z),
        ]
        .into_iter()
        .any(|(min, size)| min.checked_add((size - 1) as i32).is_none())
    {
        return Err(DensityReadbackError::UnsupportedVolume);
    }
    if reference.len() != count || candidate.len() != count {
        return Err(DensityReadbackError::Length {
            expected: count,
            reference: reference.len(),
            candidate: candidate.len(),
        });
    }

    for (index, (&cpu, &bits)) in reference.iter().zip(candidate).enumerate() {
        let finite = cpu.is_finite() && f32::from_bits(bits).is_finite();
        if !finite || cpu.to_bits() != bits {
            let column = index / volume.size_y;
            let block = [
                volume.block_x(column % volume.size_x),
                volume.block_y(index % volume.size_y),
                volume.block_z(column / volume.size_x),
            ];
            return Err(if finite {
                DensityReadbackError::Mismatch {
                    block,
                    reference: cpu.to_bits(),
                    candidate: bits,
                }
            } else {
                DensityReadbackError::NonFinite { block }
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_neighbor_cells_match_pinned_cpu_bits() {
        let volume = DensityVolume::with_block_step(5, 7, 6, -15, -63, -1);
        let grid = DensityVolume::new(2, 2, 3, -16, -64, -4, 4, 4, 4);
        let mut buffer = vec![f32::NAN; volume.size()];
        let interpolator = CellInterpolator::new(4, 4);
        for z in 0..3 {
            for x in 0..2 {
                for y in 0..2 {
                    let corner = |dx, dy, dz| {
                        let px = grid.block_x(x + dx);
                        let py = grid.block_y(y + dy);
                        let pz = grid.block_z(z + dz);
                        (((px * 747 + py * 129 + pz * 873) & 1023) - 512) as f32 / 317.0
                    };
                    interpolator.fill(
                        &mut buffer,
                        &volume,
                        [
                            grid.block_x(x) - volume.min_block_x,
                            grid.block_y(y) - volume.min_block_y,
                            grid.block_z(z) - volume.min_block_z,
                        ],
                        [
                            corner(0, 0, 0),
                            corner(1, 0, 0),
                            corner(0, 1, 0),
                            corner(1, 1, 0),
                            corner(0, 0, 1),
                            corner(1, 0, 1),
                            corner(0, 1, 1),
                            corner(1, 1, 1),
                        ],
                    );
                }
            }
        }
        assert!(buffer.iter().all(|v| v.is_finite()));
        let hash = buffer
            .iter()
            .flat_map(|v| v.to_bits().to_le_bytes())
            .fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        assert_eq!(hash, 0x6520_86e8_dd45_54a8);
    }

    #[test]
    fn readback_diagnoses_first_wrong_bit_in_volume_order() {
        let volume = DensityVolume::with_block_step(2, 2, 2, -16, -64, 15);
        let cpu = [1.0f32, 2.0, 3.0, 4.0, 5.0, -0.0, 7.0, 8.0];
        let mut bits = cpu.map(f32::to_bits);
        assert_eq!(verify_density_readback(&volume, &cpu, &bits), Ok(()));
        bits[5] = 0.0f32.to_bits();
        bits[7] = 9.0f32.to_bits();
        assert_eq!(
            verify_density_readback(&volume, &cpu, &bits),
            Err(DensityReadbackError::Mismatch {
                block: [-16, -63, 16],
                reference: 0x8000_0000,
                candidate: 0,
            })
        );
    }

    #[test]
    fn readback_rejects_malformed_lengths_and_non_finite_samples() {
        let volume = DensityVolume::with_block_step(2, 1, 1, 0, 0, 0);
        assert_eq!(
            verify_density_readback(&volume, &[1.0, 2.0], &[1.0f32.to_bits()]),
            Err(DensityReadbackError::Length {
                expected: 2,
                reference: 2,
                candidate: 1
            })
        );
        assert_eq!(
            verify_density_readback(&volume, &[1.0], &[1.0f32.to_bits(), 2.0f32.to_bits()]),
            Err(DensityReadbackError::Length {
                expected: 2,
                reference: 1,
                candidate: 2
            })
        );
        assert_eq!(
            verify_density_readback(
                &volume,
                &[1.0, f32::NAN],
                &[1.0f32.to_bits(), f32::NAN.to_bits()]
            ),
            Err(DensityReadbackError::NonFinite { block: [1, 0, 0] })
        );
    }

    #[test]
    fn readback_checks_dimensions_before_any_access() {
        let unit = DensityVolume::with_block_step(1, 1, 1, 0, 0, 0);
        for invalid in [
            DensityVolume { size_y: 0, ..unit },
            DensityVolume {
                size_x: 17,
                size_y: 512,
                size_z: 16,
                ..unit
            },
            DensityVolume {
                size_x: usize::MAX,
                size_y: 2,
                ..unit
            },
            DensityVolume {
                size_x: 2,
                min_block_x: i32::MAX,
                ..unit
            },
            DensityVolume {
                step_block_z: 2,
                ..unit
            },
        ] {
            assert_eq!(
                verify_density_readback(&invalid, &[], &[]),
                Err(DensityReadbackError::UnsupportedVolume)
            );
        }
    }
}
