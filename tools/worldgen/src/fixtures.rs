use sculith_util::{
    noise::{
        gpu_interpolation::DensityGpuBatch,
        interpolation::CellInterpolator,
        perlin::{Noise, PerlinNoise},
        volume::DensityVolume,
    },
    random::xoroshiro128::Xoroshiro,
};

use crate::Result;

pub struct Window {
    pub label: &'static str,
    pub batch: DensityGpuBatch,
    pub cpu: Vec<f32>,
}

pub fn windows() -> impl Iterator<Item = Result<Window>> {
    [
        ("west", 0, [-16, -64, 0], [16, 384, 16], [4, 8]),
        ("east", 0, [0, -64, 0], [16, 384, 16], [4, 8]),
        ("max-clipped", 42, [-17, -65, 15], [16, 512, 16], [4, 4]),
        ("cropped", 1, [-15, -63, -1], [5, 7, 6], [8, 4]),
        ("subnormal", 0, [0, 0, 0], [8, 8, 8], [8, 8]),
        ("negative-zero", 0, [0, 0, 0], [1, 1, 1], [4, 8]),
    ]
    .into_iter()
    .map(|(label, seed, [x, y, z], [sx, sy, sz], [xz, height])| {
        let volume = DensityVolume::with_block_step(sx, sy, sz, x, y, z);
        let noise = PerlinNoise::new(&mut Xoroshiro::from_seed(seed));
        let sample = |x, y, z| {
            noise.get(
                f64::from(x) / 64.0,
                f64::from(y) / 32.0,
                f64::from(z) / 64.0,
            )
        };
        let mut corners = Vec::new();
        let mut cpu = vec![f32::NAN; volume.size()];
        let kernel = CellInterpolator::new(xz, height);
        // Enumerate world-space cells independently of the packed shader indices.
        let axis = |lo: i32, hi: i32, step: i32| {
            (lo.div_euclid(step)..=hi.div_euclid(step)).map(move |cell| {
                let first = cell * step;
                // The router only samples the next corner when needed.
                [first, if first == hi { first } else { first + step }]
            })
        };
        for [z0, z1] in axis(z, volume.max_block_z(), xz) {
            for [x0, x1] in axis(x, volume.max_block_x(), xz) {
                for [y0, y1] in axis(y, volume.max_block_y(), height) {
                    let values = match label {
                        "negative-zero" => [-0.0, -1.0, -2.0, -3.0, -4.0, -5.0, -6.0, -7.0],
                        "subnormal" => [f32::from_bits(1), 0.75, -0.5, 2.0, 0.5, 0.25, -1.0, 0.0],
                        _ => [
                            sample(x0, y0, z0),
                            sample(x1, y0, z0),
                            sample(x0, y1, z0),
                            sample(x1, y1, z0),
                            sample(x0, y0, z1),
                            sample(x1, y0, z1),
                            sample(x0, y1, z1),
                            sample(x1, y1, z1),
                        ],
                    };
                    kernel.fill(&mut cpu, &volume, [x0 - x, y0 - y, z0 - z], values);
                    corners.push(values);
                }
            }
        }
        let batch = DensityGpuBatch::prepare(volume, xz as u32, height as u32, &corners)
            .map_err(|error| format!("{label}: {error:?}"))?;
        Ok(Window { label, batch, cpu })
    })
}
