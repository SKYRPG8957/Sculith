use super::{
    BlockBox, BlockId, BlockPos, ProtoChunk, RandomGenerator, RandomImpl, Rotation, ShipwreckPiece,
    StructurePieceBase, Vector3, get_template,
};
use crate::generation::{get_world_gen, proto_chunk_test::stage_parity::TestBlockRegistry};
use sculith_data::dimension::Dimension;
use sculith_util::{random::worldgen_random::WorldgenRandom, world_seed::Seed};

// Paper 26.4.1, world seed zero. Replay each chunk's decoration stream at the
// recorded template height, independently of terrain and neighbour load order.
fn check_slice(
    piece: &mut ShipwreckPiece,
    (cx, cz): (i32, i32),
    decoration_seed: u64,
    expected: &[(BlockPos, &str, i64)],
) -> Result<(), &'static str> {
    let world = get_world_gen(
        Seed(0),
        Dimension::OVERWORLD,
        true,
        Vec::new(),
        String::new(),
    );
    let mut chunk = ProtoChunk::new(cx, cz, &world);
    let bottom = i32::from(chunk.bottom_y());
    let top = bottom + i32::from(chunk.height()) - 1;
    let slice = BlockBox::new(cx * 16, bottom, cz * 16, cx * 16 + 15, top, cz * 16 + 15);
    let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(decoration_seed));
    piece.place(&mut chunk, &TestBlockRegistry, &mut random, 0, &slice);

    let entities = chunk.take_pending_block_entities();
    assert_eq!(entities.len(), expected.len());
    for &(pos, table, seed) in expected {
        assert!(slice.contains_pos(&pos.0));
        assert_eq!(chunk.get_block_state(&pos.0).to_block_id(), BlockId::CHEST);
        let chest = entities
            .iter()
            .find(|nbt| {
                nbt.get_int("x") == Some(pos.0.x)
                    && nbt.get_int("y") == Some(pos.0.y)
                    && nbt.get_int("z") == Some(pos.0.z)
            })
            .ok_or("missing shipwreck chest")?;
        assert_eq!(chest.get_string("id"), Some("minecraft:chest"));
        assert_eq!(chest.get_string("LootTable"), Some(table));
        assert_eq!(chest.get_long("LootTableSeed"), Some(seed));
    }

    // A marker outside the slice must not perturb subsequent generation.
    let mut control = WorldgenRandom::from_seed(decoration_seed);
    for _ in 0..expected.len() * 2 {
        control.next_i64();
    }
    assert_eq!(random.next_i64(), control.next_i64());
    Ok(())
}

#[test]
fn single_supply_chest_in_neighbouring_chunk() -> Result<(), &'static str> {
    let mut wreck = ShipwreckPiece::new(
        get_template("shipwreck/rightsideup_fronthalf").ok_or("missing front half")?,
        Vector3::new(-608, 38, -560),
        Rotation::CounterClockwise90,
        false,
    );
    wreck.adjust_position_height(38);
    check_slice(&mut wreck, (-38, -35), 0x2a7c_eab8_2a27_7c13, &[])?;
    check_slice(
        &mut wreck,
        (-39, -35),
        0x87b2_a23b_5e65_4ea3,
        &[(
            BlockPos::new(-611, 40, -545),
            "minecraft:chests/shipwreck_supply",
            -5_618_713_744_096_661_168,
        )],
    )
}

#[test]
fn two_chests_share_one_stream_and_treasure_uses_the_next_chunk() -> Result<(), &'static str> {
    let mut wreck = ShipwreckPiece::new(
        get_template("shipwreck/upsidedown_full_degraded").ok_or("missing full wreck")?,
        Vector3::new(-1520, 46, -1024),
        Rotation::Clockwise90,
        false,
    );
    wreck.adjust_position_height(46);
    check_slice(
        &mut wreck,
        (-95, -64),
        0x5d5c_3938_735b_1bd3,
        &[
            (
                BlockPos::new(-1518, 51, -1010),
                "minecraft:chests/shipwreck_map",
                -2_711_581_983_339_304_388,
            ),
            (
                BlockPos::new(-1509, 51, -1009),
                "minecraft:chests/shipwreck_supply",
                -5_690_287_155_767_900_262,
            ),
        ],
    )?;
    check_slice(
        &mut wreck,
        (-96, -64),
        0xba91_f0bb_a798_ee63,
        &[(
            BlockPos::new(-1525, 48, -1011),
            "minecraft:chests/shipwreck_treasure",
            -1_595_759_088_717_842_768,
        )],
    )
}

#[test]
fn beached_wreck_uses_marker_order_after_the_height_is_fixed() -> Result<(), &'static str> {
    let mut wreck = ShipwreckPiece::new(
        get_template("shipwreck/sideways_full").ok_or("missing beached wreck")?,
        Vector3::new(224, 58, 128),
        Rotation::Clockwise90,
        true,
    );
    wreck.adjust_position_height(58);
    check_slice(
        &mut wreck,
        (13, 8),
        0x6b78_0a65_56cf_bf94,
        &[(
            BlockPos::new(219, 60, 142),
            "minecraft:chests/shipwreck_treasure",
            5_793_371_822_954_139_983,
        )],
    )?;
    check_slice(
        &mut wreck,
        (14, 9),
        0x1328_9e64_0250_4794,
        &[
            (
                BlockPos::new(235, 61, 144),
                "minecraft:chests/shipwreck_supply",
                -6_977_426_563_619_235_046,
            ),
            (
                BlockPos::new(224, 61, 145),
                "minecraft:chests/shipwreck_map",
                -1_727_584_034_355_291_285,
            ),
        ],
    )
}
