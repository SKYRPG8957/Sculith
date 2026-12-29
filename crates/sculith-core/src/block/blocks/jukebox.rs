use std::sync::Arc;

use crate::block::entities::BlockEntity;
use crate::block::entities::jukebox::JukeboxBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, EmitsRedstonePowerArgs, GetComparatorOutputArgs, GetRedstonePowerArgs,
    GetStateForNeighborUpdateArgs, NormalUseArgs, OnNeighborUpdateArgs, OnPlaceArgs,
    OnStateReplacedArgs, PlacedArgs, PlayerPlacedArgs, UseWithItemArgs,
};
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use crate::world::World;
use rand::{RngExt, rng};
use sculith_data::data_component_impl::JukeboxPlayableImpl;
use sculith_data::entity::EntityType;
use sculith_data::game_event::GameEvent;
use sculith_data::jukebox_song::JukeboxSong;
use sculith_data::world::WorldEvent;
use sculith_data::{
    Block, BlockStateId,
    block_properties::{BlockProperties, ChestLikeProperties, ChestType, JukeboxLikeProperties},
    tag,
};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

use tracing::error;

#[sculith_block("minecraft:jukebox")]
pub struct JukeboxBlock;

impl JukeboxBlock {
    fn has_record_state(_block: &Block, state_id: BlockStateId) -> bool {
        JukeboxLikeProperties::from_state_id(state_id).has_record
    }

    pub(in crate::block) fn with_record(state: BlockStateId, has_record: bool) -> BlockStateId {
        let mut props = JukeboxLikeProperties::from_state_id(state);
        props.has_record = has_record;
        props.to_state_id(&Block::JUKEBOX)
    }

    fn set_record_state(has_record: bool, block: &Block, position: &BlockPos, world: &Arc<World>) {
        let state = world.get_block_state_id(position);
        if state.to_block_id() == block.id {
            world.set_block_state(
                position,
                Self::with_record(state, has_record),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }

    pub(in crate::block) fn playlist_container(
        world: &World,
        position: &BlockPos,
    ) -> Option<Arc<dyn BlockEntity>> {
        let above = position.up();
        let state = world.get_block_state_id_if_loaded(&above)?;
        let id = state.to_block_id();
        if !id.has_tag(tag::Block::MINECRAFT_JUKEBOX_CONTAINERS)
            || !ChestLikeProperties::handles_block_id(id)
            || ChestLikeProperties::from_state_id(state).r#type != ChestType::Single
        {
            return None;
        }
        let actor = world.get_block_entity(&above)?;
        super::chests::chest_actor_matches(state.to_block(), actor.as_ref()).then_some(actor)
    }

    fn playlist_state(world: &World, position: &BlockPos, state: BlockStateId) -> BlockStateId {
        let mut props = JukeboxLikeProperties::from_state_id(state);
        props.playlist_mode = Self::playlist_container(world, position).is_some();
        props.to_state_id(&Block::JUKEBOX)
    }

    /// Drops the record from the jukebox - matches vanilla's `JukeboxBlockEntity.dropRecord()`
    /// Spawns item at (pos + 0.5, pos + 1.01, pos + 0.5) with horizontal random offset
    fn drop_record(position: &BlockPos, world: &Arc<World>) {
        if let Some(block_entity) = world.get_block_entity(position)
            && let Some(jukebox_entity) = block_entity.as_any().downcast_ref::<JukeboxBlockEntity>()
        {
            let record = jukebox_entity.clear_record();
            if !record.is_empty() {
                // Vanilla: Vec3d.add(pos, 0.5, 1.01, 0.5).addHorizontalRandom(random, 0.7F)
                // addHorizontalRandom adds random in range [-0.35, 0.35] to x and z
                let spawn_pos = Vector3::new(
                    f64::from(position.0.x) + 0.5 + rng().random_range(-0.35..0.35),
                    f64::from(position.0.y) + 1.01,
                    f64::from(position.0.z) + 0.5 + rng().random_range(-0.35..0.35),
                );

                let entity = Entity::new(world.clone(), spawn_pos, &EntityType::ITEM);
                // Vanilla: setToDefaultPickupDelay() = 10 ticks
                let item_entity = Arc::new(ItemEntity::new(entity, record));
                world.spawn_entity(item_entity);
            }
        }
    }

    /// Stops the music and updates block state
    fn stop_playing(block: &Block, position: &BlockPos, world: &Arc<World>) {
        Self::set_record_state(false, block, position, world);
        world.emit_game_event(GameEvent::BlockChange.name(), position.to_centered_f64());
        world.update_neighbors(position, None);
    }

    /// Starts playing music
    fn start_playing(position: &BlockPos, world: &Arc<World>, song_id: u32) {
        world.sync_world_event(WorldEvent::SoundPlayJukeboxSong, *position, song_id as i32);
    }
}

impl BlockBehaviour for JukeboxBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        Self::playlist_state(args.world, args.position, args.block.default_state.id)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        Self::playlist_state(args.world, args.position, args.state_id)
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let state = args.world.get_block_state_id(args.position);
        if state.to_block_id() == args.block.id {
            let updated = Self::playlist_state(args.world, args.position, state);
            if updated != state {
                let _ = args.world.set_block_state_if(
                    args.position,
                    updated,
                    BlockFlags::NOTIFY_LISTENERS,
                    |current| current == state,
                );
            }
        }
    }

    /// Called when the jukebox is placed - creates the block entity
    fn placed(&self, args: PlacedArgs<'_>) {
        let block_entity = JukeboxBlockEntity::new(*args.position);
        block_entity.set_world(Arc::downgrade(args.world));
        args.world.add_block_entity(Arc::new(block_entity));
    }

    fn player_placed(&self, args: PlayerPlacedArgs<'_>) {
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(jukebox_entity) = block_entity.as_any().downcast_ref::<JukeboxBlockEntity>()
            && !jukebox_entity.get_record().is_empty()
        {
            Self::set_record_state(true, args.block, args.position, args.world);
        }
    }

    /// Called when player right-clicks with empty hand or non-disc item
    /// Vanilla: `JukeboxBlock.onUse()` - drops record if present
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        let state_id = args.world.get_block_state(args.position).id;

        // Vanilla: if (state.get(HAS_RECORD) && world.getBlockEntity(pos) instanceof JukeboxBlockEntity lv)
        if Self::has_record_state(args.block, state_id) {
            // Drop the record
            Self::drop_record(args.position, args.world);
            // Stop the music and update block state
            Self::stop_playing(args.block, args.position, args.world);
            return BlockActionResult::Success;
        }

        BlockActionResult::Pass
    }

    /// Called when player right-clicks with an item
    /// Vanilla: `JukeboxBlock.onUseWithItem()` -> `JukeboxPlayableComponent.tryPlayStack()`
    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        let world = args.world;
        let state_id = world.get_block_state(args.position).id;

        // Vanilla: if (state.get(HAS_RECORD)) return PASS_TO_DEFAULT_BLOCK_ACTION
        if Self::has_record_state(args.block, state_id) {
            return BlockActionResult::PassToDefaultBlockAction;
        }

        let item_stack = &mut *args.item_stack;

        // Vanilla: JukeboxPlayableComponent lv = stack.get(DataComponentTypes.JUKEBOX_PLAYABLE)
        let jukebox_playable = item_stack
            .get_data_component::<JukeboxPlayableImpl>()
            .map(|i| i.song);

        // Vanilla: if (lv == null) return PASS_TO_DEFAULT_BLOCK_ACTION
        let Some(jukebox_playable) = jukebox_playable else {
            return BlockActionResult::PassToDefaultBlockAction;
        };

        let Some(song_name) = jukebox_playable.rsplit(':').next() else {
            return BlockActionResult::PassToDefaultBlockAction;
        };

        let Some(jukebox_song) = JukeboxSong::from_name(song_name) else {
            error!("Jukebox playable song not registered: {song_name}");
            return BlockActionResult::PassToDefaultBlockAction;
        };

        let Some(block_entity) = world.get_block_entity(args.position) else {
            return BlockActionResult::PassToDefaultBlockAction;
        };
        let Some(jukebox) = block_entity.as_any().downcast_ref::<JukeboxBlockEntity>() else {
            return BlockActionResult::PassToDefaultBlockAction;
        };
        jukebox.set_world(Arc::downgrade(world));
        if !jukebox.try_insert_record(jukebox_song, || {
            item_stack.split_unless_creative(args.player.gamemode.load(), 1)
        }) {
            return BlockActionResult::Pass;
        }

        Self::set_record_state(true, args.block, args.position, world);
        if Self::playlist_container(world, args.position).is_none() {
            world.emit_game_event(
                GameEvent::BlockChange.name(),
                args.position.to_centered_f64(),
            );
        }

        // Start playing the music (client-side audio) and notify redstone neighbors
        Self::start_playing(args.position, world, jukebox_song.get_id());
        world.update_neighbors(args.position, None);

        args.player.increment_stat(
            sculith_data::statistic::StatisticCategory::Custom,
            sculith_data::statistic::CustomStatistic::PlayRecord as i32,
            1,
        );

        BlockActionResult::Success
    }

    /// Vanilla: `JukeboxBlock.affectNeighborsAfterRemoval()` -> `Containers.updateNeighboursAfterDestroy()`
    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        args.world
            .update_neighbour_for_output_signal(args.position, args.block);
    }

    /// Vanilla: `JukeboxBlock.emitsRedstonePower()` returns true
    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    /// Vanilla: Returns 15 if playing, 0 otherwise
    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        // Vanilla: return world.getBlockEntity(pos) instanceof JukeboxBlockEntity lv && lv.getManager().isPlaying() ? 15 : 0
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(jukebox_entity) = block_entity.as_any().downcast_ref::<JukeboxBlockEntity>()
            && jukebox_entity.is_playing()
        {
            15
        } else {
            0
        }
    }

    /// Vanilla: Returns the song's comparator output (0-15)
    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        // Vanilla: return world.getBlockEntity(pos) instanceof JukeboxBlockEntity lv ? lv.getComparatorOutput() : 0
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(jukebox_entity) = block_entity.as_any().downcast_ref::<JukeboxBlockEntity>()
        {
            let record = jukebox_entity.get_record();
            // Get the song from the record's jukebox_playable component
            if let Some(playable) = record.get_data_component::<JukeboxPlayableImpl>()
                && let Some(song_name) = playable.song.rsplit(':').next()
                && let Some(song) = JukeboxSong::from_name(song_name)
            {
                return Some(song.comparator_output());
            }
        }
        Some(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;

    #[tokio::test]
    async fn playlist_mode_tracks_only_a_single_container_and_preserves_the_record()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let pos = BlockPos::new(8, 64, 8);
        let state = JukeboxBlock::with_record(Block::JUKEBOX.default_state.id, true);
        world.set_block_state(&pos, state, BlockFlags::NOTIFY_ALL);
        let entity = world.get_block_entity(&pos).ok_or("missing jukebox")?;
        let mut chest = ChestLikeProperties::default(&Block::CHEST);
        chest.r#type = ChestType::Left;
        for (above, expected) in [
            (Block::CHEST.default_state.id, true),
            (chest.to_state_id(&Block::CHEST), false),
            (Block::BARREL.default_state.id, false),
            (Block::TRAPPED_CHEST.default_state.id, true),
            (Block::AIR.default_state.id, false),
        ] {
            world.set_block_state(&pos.up(), above, BlockFlags::NOTIFY_ALL);
            let live = world.get_block_state_id(&pos);
            let props = JukeboxLikeProperties::from_state_id(live);
            assert_eq!((props.playlist_mode, props.has_record), (expected, true));
            let empty =
                JukeboxLikeProperties::from_state_id(JukeboxBlock::with_record(live, false));
            assert_eq!((empty.playlist_mode, empty.has_record), (expected, false));
            assert!(
                world
                    .get_block_entity(&pos)
                    .is_some_and(|current| Arc::ptr_eq(&current, &entity))
            );
        }
        Ok(())
    }
}
