#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use criterion::{Criterion, criterion_group, criterion_main};
use sculith_data::{Block, BlockStateId, dimension::Dimension};
use sculith_util::{math::vector2::Vector2, world_seed::Seed};
use sculith_world::{
    chunk::{
        ChunkData,
        format::{anvil::SingleChunkDataSerializer, pump::PumpFile},
        io::RegionFile,
    },
    chunk_system::{Chunk, StagedChunkEnum, generate_single_chunk},
    generation::{get_world_gen, proto_chunk::ProtoChunk},
    world::WorldPortalExt,
};
use std::hint::black_box;

struct BlockRegistry;

impl WorldPortalExt for BlockRegistry {
    fn can_place_at(
        &self,
        _block: &sculith_data::Block,
        _state: &sculith_data::BlockState,
        _block_accessor: &dyn sculith_world::world::BlockAccessor,
        _block_pos: &sculith_util::math::position::BlockPos,
    ) -> bool {
        true
    }

    fn mirror(
        &self,
        block: &sculith_data::Block,
        state_id: BlockStateId,
        mirror: sculith_data::Mirror,
    ) -> &'static sculith_data::BlockState {
        block.mirror(state_id, mirror)
    }

    fn rotate(
        &self,
        block: &sculith_data::Block,
        state_id: BlockStateId,
        rotation: sculith_data::Rotation,
    ) -> &'static sculith_data::BlockState {
        block.rotate(state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        _cache: &mut dyn sculith_world::generation::proto_chunk::GenerationCache,
        _biome: &'static sculith_data::chunk::Biome,
        _chunk_x: i32,
        _chunk_z: i32,
    ) {
    }
}

fn bench_pump_frames(
    c: &mut Criterion,
    chunk: &ChunkData,
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = chunk.to_pump_bytes()?;
    let frame = PumpFile::encode_chunk(bytes.clone(), &())?;
    assert_eq!(PumpFile::decode_chunk(frame.clone())?, bytes);
    c.bench_function("chunk_pump_frame_encode", |b| {
        b.iter(|| PumpFile::encode_chunk(black_box(bytes.clone()), &()));
    });
    c.bench_function("chunk_pump_frame_decode", |b| {
        b.iter(|| PumpFile::decode_chunk(black_box(frame.clone())));
    });
    Ok(())
}

fn bench_chunk_deserialization(c: &mut Criterion) {
    let dimension = Dimension::OVERWORLD;
    let world_gen = get_world_gen(Seed(42), dimension, false, Vec::new(), String::new());
    let chunk = generate_single_chunk(&world_gen, &BlockRegistry, 0, 0, StagedChunkEnum::Full);
    let Chunk::Level(chunk) = chunk else {
        panic!("full generation must return a level chunk");
    };
    let bytes = chunk
        .to_bytes()
        .expect("failed to serialize benchmark chunk");
    let pump_bytes = chunk
        .to_pump_bytes()
        .expect("failed to serialize benchmark pump chunk");
    let position = Vector2::new(chunk.x, chunk.z);
    assert!(bench_pump_frames(c, &chunk).is_ok());

    c.bench_function("chunk_nbt_serialization", |b| {
        b.iter(|| {
            black_box(
                black_box(&chunk)
                    .to_bytes()
                    .expect("failed to serialize benchmark chunk"),
            );
        });
    });

    c.bench_function("chunk_pump_serialization", |b| {
        b.iter(|| {
            black_box(
                black_box(&chunk)
                    .to_pump_bytes()
                    .expect("failed to serialize benchmark pump chunk"),
            );
        });
    });

    c.bench_function("chunk_nbt_deserialization", |b| {
        b.iter(|| {
            black_box(
                ChunkData::from_bytes(black_box(&bytes), position)
                    .expect("failed to deserialize benchmark chunk"),
            );
        });
    });

    c.bench_function("chunk_pump_deserialization", |b| {
        b.iter(|| {
            black_box(
                ChunkData::from_bytes(black_box(&pump_bytes), position)
                    .expect("failed to deserialize benchmark pump chunk"),
            );
        });
    });

    let flat = ChunkData::empty(0, 0);
    let floor = Dimension::OVERWORLD.min_y;
    for (offset, block) in [Block::BEDROCK, Block::DIRT, Block::DIRT, Block::GRASS_BLOCK]
        .into_iter()
        .enumerate()
    {
        for x in 0..16 {
            for z in 0..16 {
                flat.set_block_absolute_y(x, floor + offset as i32, z, block.default_state.id);
            }
        }
    }

    for (name, saved) in [
        ("flat_chunk_resume", &flat),
        ("noise_chunk_resume", &*chunk),
    ] {
        c.bench_function(name, |b| {
            b.iter(|| black_box(ProtoChunk::from_chunk_data(black_box(saved), &world_gen)));
        });
    }
}

criterion_group!(benches, bench_chunk_deserialization);
criterion_main!(benches);
