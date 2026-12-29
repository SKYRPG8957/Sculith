use crate::population_seed_fn;

use super::{
    RandomDeriver, RandomGenerator, RandomImpl, gaussian::GaussianGenerator, get_decorator_seed,
    xoroshiro128::Xoroshiro,
};

/// A Xoroshiro source accessed through Java `WorldgenRandom` bit-source semantics.
///
/// `WorldgenRandom::next(bits)` takes the high bits of a complete underlying
/// `nextLong()` draw. This differs from direct `XoroshiroRandomSource` methods.
pub struct WorldgenRandom {
    source: Xoroshiro,
    internal_next_gaussian: Option<f64>,
}

/// The shared random source for one chunk's structure and feature decoration.
pub struct DecorationRandom {
    population_seed: u64,
    random: RandomGenerator,
}

impl DecorationRandom {
    /// Start at the block coordinates of the chunk's northwest corner.
    #[must_use]
    pub fn new(world_seed: u64, block_x: i32, block_z: i32) -> Self {
        let population_seed = WorldgenRandom::get_population_seed(world_seed, block_x, block_z);
        Self {
            population_seed,
            random: RandomGenerator::Worldgen(WorldgenRandom::from_seed(population_seed)),
        }
    }

    /// Java's feature reseed resets the bit source. The spare normal sample
    /// belongs to the enclosing worldgen generator and survives until used.
    pub const fn for_feature(&mut self, index: usize, step: usize) -> &mut RandomGenerator {
        let seed = get_decorator_seed(self.population_seed, index as u64, step as u64);
        if let RandomGenerator::Worldgen(random) = &mut self.random {
            random.source = Xoroshiro::from_seed(seed);
        } else {
            self.random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(seed));
        }
        &mut self.random
    }
}

impl WorldgenRandom {
    population_seed_fn!();

    #[must_use]
    pub const fn from_seed(seed: u64) -> Self {
        Self {
            source: Xoroshiro::from_seed(seed),
            internal_next_gaussian: None,
        }
    }

    const fn next(&mut self, bits: u64) -> u64 {
        self.source.next(bits)
    }
}

impl GaussianGenerator for WorldgenRandom {
    fn stored_next_gaussian(&self) -> Option<f64> {
        self.internal_next_gaussian
    }

    fn set_stored_next_gaussian(&mut self, value: Option<f64>) {
        self.internal_next_gaussian = value;
    }
}

impl RandomImpl for WorldgenRandom {
    fn split(&mut self) -> Self {
        Self {
            source: self.source.split(),
            internal_next_gaussian: None,
        }
    }

    fn next_splitter(&mut self) -> RandomDeriver {
        RandomDeriver::Xoroshiro(self.source.next_splitter())
    }

    fn next_i32(&mut self) -> i32 {
        self.next(32) as i32
    }

    fn next_bounded_i32(&mut self, bound: i32) -> i32 {
        assert!(bound > 0, "bound must be positive");
        if bound & (bound - 1) == 0 {
            return ((i64::from(bound) * self.next(31) as i64) >> 31) as i32;
        }

        loop {
            let value = self.next(31) as i32;
            let result = value % bound;
            if value.wrapping_sub(result).wrapping_add(bound - 1) >= 0 {
                return result;
            }
        }
    }

    fn next_i64(&mut self) -> i64 {
        let high = self.next_i32();
        let low = self.next_i32();
        (i64::from(high) << 32).wrapping_add(i64::from(low))
    }

    fn next_bool(&mut self) -> bool {
        self.next(1) != 0
    }

    fn next_f32(&mut self) -> f32 {
        self.next(24) as f32 * 5.960_464_5E-8f32
    }

    fn next_f64(&mut self) -> f64 {
        let high = self.next(26);
        let low = self.next(27);
        ((high << 27) + low) as f64 * 1.110_223_024_625_156_5E-16
    }

    fn next_gaussian(&mut self) -> f64 {
        self.calculate_gaussian()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: u64 = 1_786_192_857_164_469_025;

    #[test]
    fn decoration_seed_matches_vanilla() {
        let chunk_86 = WorldgenRandom::get_population_seed(SEED, 86 << 4, 600 << 4);
        let chunk_87 = WorldgenRandom::get_population_seed(SEED, 87 << 4, 600 << 4);
        assert_eq!(chunk_86, 0x36e9_895d_da2b_ad81);
        assert_eq!(chunk_87, 0xcdc9_553d_e86a_6171);
        assert_eq!(get_decorator_seed(chunk_86, 69, 9), 0x36e9_895d_da2d_0d56);
        assert_eq!(get_decorator_seed(chunk_87, 69, 9), 0xcdc9_553d_e86b_c146);
    }

    #[test]
    fn decoration_keeps_one_gaussian_across_features_but_not_chunks() {
        // Paper 26.4.1, world seed zero, chunk (280, -52), decoration step 7.
        // Force one Gaussian draw to leave the second sample of the pair.
        let mut chunk = DecorationRandom::new(0, 280 << 4, -52 << 4);
        let first = chunk.for_feature(2, 7);
        assert_eq!(first.next_i32(), 1_477_792_235);
        assert!((first.next_gaussian() + 0.558_886_855_144_134).abs() < 1e-14);

        // Interleave another chunk on the same worker while the spare is live.
        let mut other = DecorationRandom::new(0, 276 << 4, -56 << 4);
        let second = other.for_feature(2, 7);
        assert_eq!(second.next_i32(), -547_154_212);
        assert!((second.next_gaussian() + 0.287_370_142_713_409_27).abs() < 1e-14);

        let next = chunk.for_feature(3, 7);
        assert_eq!(next.next_i32(), -1_923_425_641);
        assert!((next.next_gaussian() + 0.007_213_748_467_309_054).abs() < 1e-14);
        assert_eq!(next.next_i32(), -1_161_876_727);

        let second_next = other.for_feature(3, 7);
        assert_eq!(second_next.next_i32(), -1_595_062_665);
        assert!((second_next.next_gaussian() + 0.408_494_593_548_075_6).abs() < 1e-14);
        assert_eq!(second_next.next_i32(), -1_735_592_415);

        let mut independent = DecorationRandom::new(0, 280 << 4, -52 << 4);
        let fresh = independent.for_feature(3, 7);
        assert_eq!(fresh.next_i32(), -1_923_425_641);
        assert!((fresh.next_gaussian() - 1.626_940_572_640_867_7).abs() < 1e-14);
        assert_eq!(fresh.next_i32(), 232_624_880);
    }

    #[test]
    fn reseeding_keeps_each_decorators_ordinary_random_sequence() {
        let mut chunk = DecorationRandom::new(SEED, 86 << 4, 600 << 4);
        let population = WorldgenRandom::get_population_seed(SEED, 86 << 4, 600 << 4);
        for (index, step) in [(0, 0), (2, 7), (3, 7), (69, 9)] {
            let shared = chunk.for_feature(index, step);
            let seed = get_decorator_seed(population, index as u64, step as u64);
            let mut fresh = WorldgenRandom::from_seed(seed);
            for _ in 0..8 {
                assert_eq!(shared.next_i64(), fresh.next_i64());
                assert_eq!(shared.next_bounded_i32(17), fresh.next_bounded_i32(17));
                assert_eq!(shared.next_f32().to_bits(), fresh.next_f32().to_bits());
            }
            let _ = shared.next_gaussian();
        }
    }

    #[test]
    fn dry_grass_modifier_draws_match_vanilla() {
        let mut chunk_86 = WorldgenRandom::from_seed(0x36e9_895d_da2d_0d56);
        assert_eq!(chunk_86.next_f32().to_bits(), 0x3db2_ba18);
        assert_eq!(chunk_86.next_bounded_i32(16), 10);
        assert_eq!(chunk_86.next_bounded_i32(16), 6);
        assert_eq!(
            [
                chunk_86.next_bounded_i32(8),
                chunk_86.next_bounded_i32(8),
                chunk_86.next_bounded_i32(4),
                chunk_86.next_bounded_i32(4),
                chunk_86.next_bounded_i32(8),
                chunk_86.next_bounded_i32(8),
            ],
            [6, 5, 1, 3, 7, 7]
        );

        let mut chunk_87 = WorldgenRandom::from_seed(0xcdc9_553d_e86b_c146);
        assert_eq!(chunk_87.next_f32().to_bits(), 0x3f64_187a);
    }
}
