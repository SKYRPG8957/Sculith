use super::surface_biomes;
use crate::generation::{generator::WorldGenerator, get_world_gen, proto_chunk::ProtoChunk};
use sculith_data::{Block, dimension::Dimension};
use sculith_util::world_seed::Seed;

#[test]
fn cave_materials_before_decoration_match_java() -> Result<(), &'static str> {
    // Paper 26.4.1 build 93, seed 0. Sample ChunkStatus.TERRAIN before ores
    // and structures replace the cave walls. Hash Y, then Z, then X, using
    // 1..=4 for the materials below and 0 for all other block types.
    let world = get_world_gen(
        Seed(0),
        Dimension::OVERWORLD,
        false,
        Vec::new(),
        String::new(),
    );
    let WorldGenerator::Noise(generator) = &*world else {
        return Err("expected an overworld noise generator");
    };
    let materials = [
        Block::PACKED_ICE.id,
        Block::CALCITE.id,
        Block::SULFUR.id,
        Block::CINNABAR.id,
    ];
    for (cx, cz, counts, hash) in [
        (280, -52, [10454, 2053, 0, 0], 0xf0e5_8e6f_ea4c_7f05),
        (-112, -32, [0, 0, 6144, 9222], 0x1be6_31b2_3ed8_4bdd),
        (276, -56, [5189, 878, 0, 0], 0xb13d_1796_3775_16d6),
        (284, -44, [15993, 2792, 0, 0], 0x701d_782c_02d6_1240),
    ] {
        let mut chunk = ProtoChunk::new(cx, cz, &world);
        chunk.step_to_biomes(generator);
        chunk.set_structure_starts(generator);
        chunk.set_structure_references(generator);
        chunk.step_to_noise(generator);
        chunk.step_to_surface(generator, &surface_biomes(&world, cx, cz));
        chunk.step_to_carvers(generator);

        let mut found = [0; 4];
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for y in -48..32 {
            for z in 0..16 {
                for x in 0..16 {
                    let block = chunk
                        .get_block_state_raw(x, y - i32::from(chunk.bottom_y()), z)
                        .to_block_id();
                    if let Some(slot) = materials.iter().position(|&id| id == block) {
                        found[slot] += 1;
                        digest ^= (slot + 1) as u64;
                    }
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        assert_eq!(found, counts, "cave counts at chunk ({cx}, {cz})");
        assert_eq!(digest, hash, "cave positions at chunk ({cx}, {cz})");
    }
    Ok(())
}

#[test]
fn basalt_deltas_do_not_treat_the_world_bottom_as_a_ceiling() -> Result<(), &'static str> {
    // Paper 26.4.1 build 93, seed zero. The basal rock is uninterrupted
    // down to the generation limit, while an actual cavity starts higher up.
    let world = get_world_gen(
        Seed(0),
        Dimension::THE_NETHER,
        false,
        Vec::new(),
        String::new(),
    );
    let WorldGenerator::Noise(generator) = &*world else {
        return Err("expected a Nether noise generator");
    };
    let (cx, cz) = (-13, -7);
    let mut chunk = ProtoChunk::new(cx, cz, &world);
    chunk.step_to_biomes(generator);
    chunk.set_structure_starts(generator);
    chunk.set_structure_references(generator);
    chunk.step_to_noise(generator);
    chunk.step_to_surface(generator, &surface_biomes(&world, cx, cz));

    let at = |x, y, z| chunk.get_block_state_raw(x, y, z).to_block_id();
    for (y, expected) in [(0, 0), (1, 53), (2, 105), (3, 141), (4, 208)] {
        let mut rock = 0;
        for x in 0..16 {
            for z in 0..16 {
                let block = at(x, y, z);
                assert!(block == Block::BEDROCK.id || block == Block::NETHERRACK.id);
                rock += i32::from(block == Block::NETHERRACK.id);
            }
        }
        assert_eq!(rock, expected, "netherrack in layer {y}");
    }
    assert_eq!(at(4, 2, 11), Block::NETHERRACK.id);
    assert_eq!(at(11, 60, 12), Block::AIR.id);
    assert_eq!(at(11, 61, 12), Block::BASALT.id);
    Ok(())
}
