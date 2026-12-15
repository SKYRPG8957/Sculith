//! Integer batch proximity with exact scalar and AVX2 implementations.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchError {
    NegativeRadius,
    LengthMismatch,
}

/// Tests inclusive distance to a point in the X/Z plane. Invalid input leaves
/// all output unchanged; the calculation covers the complete i32 coordinate range.
pub fn within_radius(
    points: &[[i32; 2]],
    center: [i32; 2],
    radius: i32,
    output: &mut [bool],
) -> Result<(), BatchError> {
    if radius < 0 {
        return Err(BatchError::NegativeRadius);
    }
    if points.len() != output.len() {
        return Err(BatchError::LengthMismatch);
    }
    #[cfg(target_arch = "x86_64")]
    if points.len() >= 16 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is detected on the running CPU before invoking this function.
        unsafe { avx2(points, center, radius, output) };
        return Ok(());
    }
    scalar(points, center, radius, output);
    Ok(())
}

fn scalar(points: &[[i32; 2]], center: [i32; 2], radius: i32, output: &mut [bool]) {
    let radius = i64::from(radius);
    let limit = radius * radius;
    for (&[x, z], out) in points.iter().zip(output) {
        let dx = (i64::from(x) - i64::from(center[0])).abs();
        let dz = (i64::from(z) - i64::from(center[1])).abs();
        *out = dx <= radius && dz <= radius && dx * dx + dz * dz <= limit;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn avx2(points: &[[i32; 2]], center: [i32; 2], radius: i32, output: &mut [bool]) {
    use core::arch::x86_64::{
        _mm_set_epi32, _mm256_add_epi64, _mm256_andnot_si256, _mm256_castsi256_pd,
        _mm256_cmpgt_epi64, _mm256_cvtepi32_epi64, _mm256_movemask_pd, _mm256_mul_epi32,
        _mm256_or_si256, _mm256_set1_epi64x, _mm256_setzero_si256, _mm256_sub_epi64,
        _mm256_xor_si256,
    };
    let radius = i64::from(radius);
    let radius_v = _mm256_set1_epi64x(radius);
    let square_v = _mm256_set1_epi64x(radius * radius);
    let cx = _mm256_set1_epi64x(i64::from(center[0]));
    let cz = _mm256_set1_epi64x(i64::from(center[1]));
    let (chunks, trailing_points) = points.as_chunks::<4>();
    let (destinations, trailing_output) = output.as_chunks_mut::<4>();

    for ([a, b, c, d], dest) in chunks.iter().zip(destinations.iter_mut()) {
        let x = _mm256_cvtepi32_epi64(_mm_set_epi32(d[0], c[0], b[0], a[0]));
        let z = _mm256_cvtepi32_epi64(_mm_set_epi32(d[1], c[1], b[1], a[1]));
        let dx = _mm256_sub_epi64(x, cx);
        let dz = _mm256_sub_epi64(z, cz);

        let sx = _mm256_cmpgt_epi64(_mm256_setzero_si256(), dx);
        let sz = _mm256_cmpgt_epi64(_mm256_setzero_si256(), dz);
        let abs_x = _mm256_sub_epi64(_mm256_xor_si256(dx, sx), sx);
        let abs_z = _mm256_sub_epi64(_mm256_xor_si256(dz, sz), sz);
        let outside = _mm256_or_si256(
            _mm256_cmpgt_epi64(abs_x, radius_v),
            _mm256_cmpgt_epi64(abs_z, radius_v),
        );

        // Zero rejected lanes before their low-word products. For the remaining
        // lanes both absolute differences fit in positive i32, and their two
        // squared coordinates sum to less than i64::MAX.
        let x = _mm256_andnot_si256(outside, abs_x);
        let z = _mm256_andnot_si256(outside, abs_z);
        let distance = _mm256_add_epi64(_mm256_mul_epi32(x, x), _mm256_mul_epi32(z, z));
        let rejected = _mm256_or_si256(outside, _mm256_cmpgt_epi64(distance, square_v));
        let bits = _mm256_movemask_pd(_mm256_castsi256_pd(rejected));
        for (i, out) in dest.iter_mut().enumerate() {
            *out = bits & (1 << i) == 0;
        }
    }

    scalar(trailing_points, center, radius as i32, trailing_output);
}

/// Squared distances of packed local X/Z offsets, using one dot product per
/// point. Callers supply matching slices and compare the exact result once.
pub(crate) fn local_squared_offsets(offsets: &[[i16; 2]], output: &mut [u32]) {
    debug_assert_eq!(offsets.len(), output.len());
    #[cfg(target_arch = "x86_64")]
    if offsets.len() >= 16 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is detected on the running CPU before invoking this function.
        unsafe { avx2_squared_offsets(offsets, output) };
        return;
    }
    scalar_squared_offsets(offsets, output);
}

pub(crate) fn scalar_squared_offsets(offsets: &[[i16; 2]], output: &mut [u32]) {
    for (&[x, z], out) in offsets.iter().zip(output) {
        let x = i32::from(x);
        let z = i32::from(z);
        *out = (x * x) as u32 + (z * z) as u32;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[expect(
    clippy::cast_ptr_alignment,
    reason = "AVX2 loadu/storeu explicitly accept unaligned buffers"
)]
fn avx2_squared_offsets(offsets: &[[i16; 2]], output: &mut [u32]) {
    use core::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_madd_epi16, _mm256_storeu_si256};
    let (offsets, tail) = offsets.as_chunks::<8>();
    let (output, tail_out) = output.as_chunks_mut::<8>();
    for (points, dest) in offsets.iter().zip(output) {
        // SAFETY: each slice chunk occupies 32 bytes and unaligned
        // loads/stores are supported. Dest is an exclusive mutable borrow.
        unsafe {
            let xz = _mm256_loadu_si256(core::ptr::from_ref(points).cast::<__m256i>());
            let squared = _mm256_madd_epi16(xz, xz);
            // For a pair of i16::MIN components, the signed dot product
            // wraps to 0x80000000, the exact squared distance as u32.
            _mm256_storeu_si256(core::ptr::from_mut(dest).cast::<__m256i>(), squared);
        }
    }
    scalar_squared_offsets(tail, tail_out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_circle_in_negative_space_and_invalid_input_untouched() {
        let mut result = [true; 4];
        let points = [[-3, -4], [-6, -8], [-5, -5], [2, -4]];
        assert_eq!(within_radius(&points, [-3, -4], 5, &mut result), Ok(()));
        assert_eq!(result, [true; 4]);
        assert_eq!(
            within_radius(&points, [-3, -4], -1, &mut result),
            Err(BatchError::NegativeRadius)
        );
        assert_eq!(
            within_radius(&points[..1], [0, 0], 10, &mut result),
            Err(BatchError::LengthMismatch)
        );
        assert_eq!(result, [true; 4]);
    }

    #[test]
    fn packed_dot_product_exactly_matches_scalar_including_signed_wrap() {
        let mut points = vec![
            [i16::MIN, i16::MIN],
            [i16::MIN, i16::MAX],
            [i16::MAX, i16::MAX],
            [0, 0],
        ];
        let mut state = 0x6ea9_2c80u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state as i16
        };
        points.extend((0..68).map(|_| [next(), next()]));
        for len in 0..=points.len() {
            let points = &points[..len];
            let mut actual = vec![0; len];
            let mut fallback = vec![0; len];
            local_squared_offsets(points, &mut actual);
            scalar_squared_offsets(points, &mut fallback);
            assert_eq!(actual, fallback);
            if let Some(first) = actual.first() {
                assert_eq!(*first, 1 << 31);
            }
        }
    }

    #[test]
    fn all_paths_match_wide_reference_on_extremes_and_tail_lengths() {
        let mut state = 0x3f6a_1809u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state as i32
        };
        let mut points = vec![[i32::MIN, i32::MIN], [i32::MAX, i32::MAX], [0, 0], [-1, 1]];
        points.extend((0..300).map(|_| [next(), next()]));

        for center in [
            [i32::MIN, i32::MAX],
            [0, 0],
            [-1, 1],
            [57, -80],
            [i32::MAX, i32::MAX],
        ] {
            for radius in [0, 1, 5, 1 << 30, i32::MAX] {
                for tail in 0..4 {
                    let selected = &points[..points.len() - tail];
                    let mut actual = vec![false; selected.len()];
                    let mut fallback = vec![false; selected.len()];
                    assert_eq!(within_radius(selected, center, radius, &mut actual), Ok(()));
                    scalar(selected, center, radius, &mut fallback);
                    let expected: Vec<_> = selected
                        .iter()
                        .map(|point| {
                            let x = i128::from(point[0]) - i128::from(center[0]);
                            let z = i128::from(point[1]) - i128::from(center[1]);
                            x * x + z * z <= i128::from(radius).pow(2)
                        })
                        .collect();
                    assert_eq!(actual, expected);
                    assert_eq!(fallback, expected);
                }
            }
        }
    }
}
