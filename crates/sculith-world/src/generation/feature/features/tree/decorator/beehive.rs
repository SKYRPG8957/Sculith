use sculith_data::{
    Block, BlockDirection, BlockState,
    block_properties::{BeehiveProperties, HorizontalFacing},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;

pub struct BeehiveTreeDecorator {
    pub probability: f32,
}

impl BeehiveTreeDecorator {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        log_positions: &[BlockPos],
        foliage_positions: &[BlockPos],
        decorations: &mut Vec<BlockPos>,
    ) {
        if log_positions.is_empty() || random.next_f32() >= self.probability {
            return;
        }

        let worldgen_facing = BlockDirection::South;
        let spawn_directions = [
            BlockDirection::East,
            BlockDirection::South,
            BlockDirection::West,
        ];

        let hive_y = foliage_positions.first().map_or_else(
            || {
                let last_log_y = log_positions.last().map_or(0, |p| p.0.y);
                (log_positions[0].0.y + 1 + random.next_bounded_i32(3)).min(last_log_y)
            },
            |first_leaf| (first_leaf.0.y - 1).max(log_positions[0].0.y + 1),
        );

        let mut hive_placements: Vec<BlockPos> = Vec::new();
        for log_pos in log_positions.iter().filter(|p| p.0.y == hive_y) {
            for dir in spawn_directions {
                hive_placements.push(log_pos.offset(dir.to_offset()));
            }
        }

        if hive_placements.is_empty() {
            return;
        }

        for i in (1..hive_placements.len()).rev() {
            let j = random.next_bounded_i32((i + 1) as i32) as usize;
            hive_placements.swap(i, j);
        }

        for pos in hive_placements {
            let in_front = pos.offset(worldgen_facing.to_offset());
            if chunk.is_air(&pos.0) && chunk.is_air(&in_front.0) {
                let mut props = BeehiveProperties::default(&Block::BEE_NEST);
                props.facing = HorizontalFacing::South;
                let state_id = props.to_state_id(&Block::BEE_NEST);
                chunk.set_block_state(&pos.0, BlockState::from_id(state_id));
                let num_bees = 2 + random.next_bounded_i32(2);
                let mut hive = NbtCompound::new();
                hive.put_string("id", "minecraft:beehive".into());
                hive.put_int("x", pos.0.x);
                hive.put_int("y", pos.0.y);
                hive.put_int("z", pos.0.z);
                let bees = (0..num_bees)
                    .map(|_| {
                        let mut entity = NbtCompound::new();
                        entity.put_string("id", "minecraft:bee".into());
                        let mut occupant = NbtCompound::new();
                        occupant.put_compound("entity_data", entity);
                        occupant.put_int("ticks_in_hive", random.next_bounded_i32(599));
                        occupant.put_int("min_ticks_in_hive", 600);
                        NbtTag::Compound(occupant)
                    })
                    .collect();
                hive.put_list("bees", bees);
                chunk.add_block_entity(&pos.0, hive);
                decorations.push(pos);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BeehiveTreeDecorator, BlockPos, RandomGenerator, RandomImpl};
    use crate::generation::{
        generator::{GeneratorInit, VanillaGenerator, WorldGenerator},
        proto_chunk::ProtoChunk,
    };
    use sculith_data::dimension::Dimension;
    use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    #[test]
    fn natural_nests_store_the_initial_bees_without_moving_the_random_stream()
    -> Result<(), &'static str> {
        let generator = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(42),
            Dimension::OVERWORLD,
        )));
        let mut chunk = ProtoChunk::new(0, 0, &generator);
        let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(183));
        let mut expected = RandomGenerator::Legacy(LegacyRand::from_seed(183));
        let mut placed = Vec::new();
        let logs = [BlockPos::new(7, 64, 8), BlockPos::new(7, 65, 8)];
        let leaves = [BlockPos::new(7, 66, 8)];
        BeehiveTreeDecorator { probability: 1.0 }.generate(
            &mut chunk,
            &mut random,
            &logs,
            &leaves,
            &mut placed,
        );
        let [nest] = placed.as_slice() else {
            return Err("expected a single nest");
        };
        let [data] = chunk.pending_block_entities.as_slice() else {
            return Err("expected a hive block entity");
        };
        assert_eq!(data.get_string("id"), Some("minecraft:beehive"));
        assert_eq!(data.get_int("x"), Some(nest.0.x));
        assert_eq!(data.get_int("y"), Some(nest.0.y));
        assert_eq!(data.get_int("z"), Some(nest.0.z));
        // Probability, then the three horizontal candidates shuffled in place.
        let _ = expected.next_f32();
        let _ = expected.next_bounded_i32(3);
        let _ = expected.next_bounded_i32(2);
        let count = 2 + expected.next_bounded_i32(2);
        let bees = data.get_list("bees").ok_or("missing hive occupants")?;
        assert_eq!(bees.len(), count as usize);
        for bee in bees {
            let bee = bee.extract_compound().ok_or("missing bee")?;
            let entity = bee.get_compound("entity_data").ok_or("missing bee data")?;
            assert_eq!(entity.get_string("id"), Some("minecraft:bee"));
            assert!(entity.get("UUID").is_none());
            assert_eq!(
                bee.get_int("ticks_in_hive"),
                Some(expected.next_bounded_i32(599))
            );
            assert_eq!(bee.get_int("min_ticks_in_hive"), Some(600));
        }
        assert_eq!(expected.next_i32(), random.next_i32());
        Ok(())
    }
}
