//! Rebuild the six tileable terrain materials with
//! `cargo run -p sculith-packs --example terrain_atlas`.
use anyhow::Result;
use std::{fs::File, io::BufWriter, path::Path};

const MATERIALS: [(&str, [i32; 3]); 6] = [
    ("green", [83, 125, 57]),
    ("earth", [119, 88, 62]),
    ("sand", [208, 194, 151]),
    ("snow", [222, 232, 240]),
    ("stone", [114, 115, 117]),
    ("water", [51, 93, 146]),
];

const fn noise(x: u32, z: u32, seed: u32) -> i32 {
    let mut hash = x.wrapping_mul(0x9e37_79b9) ^ z.wrapping_mul(0x7f4a_7c15) ^ seed;
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
    ((hash ^ (hash >> 13)) & 31) as i32 - 16
}

// Interpolate on a repeating lattice to keep a low-frequency pattern at
// distant mip levels without bright seams between neighboring tiles.
fn field(x: u32, z: u32, size: u32) -> i32 {
    let sample = |u, v| noise((u % 64) / size, (v % 64) / size, size);
    let blend = |a, b, t: u32| (a * (size - t) as i32 + b * t as i32) / size as i32;
    let row = |v| blend(sample(x, v), sample(x + size, v), x % size);
    blend(row(z), row(z + size), z % size)
}

fn pixel(name: &str, base: [i32; 3], x: u32, y: u32) -> [u8; 3] {
    // UV rows 16..80 form the top, 96..112 the skirt. Extend both into
    // the unused rows so linear filtering never samples the other face.
    let side = y >= 88;
    let z = if side {
        y.clamp(96, 111) - 96
    } else {
        (y + 48) % 64
    };
    let grain = noise(x, z, 79);
    let patch = field(x, z, 16) + field(x, z, 4);
    let mut tone = base;
    let value = match name {
        "green" if side && z > 2 + noise(x / 3, 0, 31).unsigned_abs() / 7 => {
            tone = [108, 78, 53];
            grain + patch / 3
        }
        "green" => {
            tone[0] += patch / 3;
            tone[2] -= patch / 4;
            patch / 2 + grain / 2
        }
        "water" => field(x, (z * 4) % 64, 8) / 2 + noise(x / 8, z, 15) / 4,
        "snow" => patch / 4 + grain / 5,
        "sand" => patch / 3 + grain / 3,
        "stone" => patch / 2 + grain / 2 + noise(x / 5, z / 3, 31) / 2,
        _ => patch / 2 + grain,
    };
    let shade = if side { 85 - z as i32 } else { 100 };
    tone.map(|v| ((v + value) * shade / 100).clamp(0, 255) as u8)
}

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/distant-terrain/pack/textures/entity");
    for (name, base) in MATERIALS {
        let file = File::create(root.join(format!("lod_{name}.png")))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), 64, 128);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        let pixels: Vec<_> = (0..128)
            .flat_map(|y| (0..64).flat_map(move |x| pixel(name, base, x, y)))
            .collect();
        writer.write_image_data(&pixels)?;
        writer.finish()?;
    }
    Ok(())
}
