use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::{
    entity::{
        EntityBase,
        player::{ItemUseSnapshot, Player},
        r#type::from_type,
    },
    item::{ItemBehaviour, ItemMetadata},
};
use sculith_data::{
    Block, BlockDirection, BlockState,
    data_component_impl::{
        BucketEntityDataImpl, CustomNameImpl, EquipmentSlot, SulfurCubeContentImpl,
    },
    entity::EntityType,
    fluid::Fluid,
    game_event::GameEvent,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
    tag::{self, Taggable},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::{chunk::BuildAccess, tick::TickPriority, world::BlockFlags};
use uuid::Uuid;

use crate::plugin::api::events::player::player_bucket::{
    PlayerBucketEmptyEvent, PlayerBucketFillEvent,
};
use crate::world::World;

pub struct EmptyBucketItem;
pub struct FilledBucketItem;
pub struct MilkBucketItem;

impl ItemMetadata for EmptyBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::BUCKET.id].into()
    }
}

impl ItemMetadata for FilledBucketItem {
    fn ids() -> Box<[u16]> {
        [
            Item::WATER_BUCKET.id,
            Item::LAVA_BUCKET.id,
            Item::POWDER_SNOW_BUCKET.id,
            Item::AXOLOTL_BUCKET.id,
            Item::COD_BUCKET.id,
            Item::SALMON_BUCKET.id,
            Item::TROPICAL_FISH_BUCKET.id,
            Item::PUFFERFISH_BUCKET.id,
            Item::TADPOLE_BUCKET.id,
            Item::SULFUR_CUBE_BUCKET.id,
        ]
        .into()
    }
}

impl ItemMetadata for MilkBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::MILK_BUCKET.id].into()
    }
}

const fn get_mob_for_bucket(item: &Item) -> Option<(&'static EntityType, Sound)> {
    if item.id == Item::AXOLOTL_BUCKET.id {
        Some((&EntityType::AXOLOTL, Sound::ItemBucketEmptyAxolotl))
    } else if item.id == Item::COD_BUCKET.id {
        Some((&EntityType::COD, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::SALMON_BUCKET.id {
        Some((&EntityType::SALMON, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::TROPICAL_FISH_BUCKET.id {
        Some((&EntityType::TROPICAL_FISH, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::PUFFERFISH_BUCKET.id {
        Some((&EntityType::PUFFERFISH, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::TADPOLE_BUCKET.id {
        Some((&EntityType::TADPOLE, Sound::ItemBucketEmptyTadpole))
    } else if item.id == Item::SULFUR_CUBE_BUCKET.id {
        Some((&EntityType::SULFUR_CUBE, Sound::ItemBucketEmptySulfurCube))
    } else {
        None
    }
}

const fn get_empty_sound(item: &Item) -> Sound {
    if let Some((_, sound)) = get_mob_for_bucket(item) {
        sound
    } else if item.id == Item::LAVA_BUCKET.id {
        Sound::ItemBucketEmptyLava
    } else if item.id == Item::POWDER_SNOW_BUCKET.id {
        Sound::ItemBucketEmptyPowderSnow
    } else {
        Sound::ItemBucketEmpty
    }
}

const fn get_fill_sound(item: &Item) -> Sound {
    if item.id == Item::LAVA_BUCKET.id {
        Sound::ItemBucketFillLava
    } else if item.id == Item::POWDER_SNOW_BUCKET.id {
        Sound::ItemBucketFillPowderSnow
    } else {
        Sound::ItemBucketFill
    }
}

fn give_filled_bucket_stack(
    stack: &mut ItemStack,
    player: &Player,
    filled: ItemStack,
    limit_creative_stack_size: bool,
) {
    player.trigger_advancement(
        crate::entity::player::advancement::trigger::AdvancementTrigger::FilledBucket {
            item_id: filled.item.registry_key.to_string(),
        },
    );
    create_filled_result(stack, player, filled, limit_creative_stack_size);
}

pub(crate) fn create_filled_result(
    stack: &mut ItemStack,
    player: &Player,
    mut filled: ItemStack,
    limit_creative_stack_size: bool,
) {
    if limit_creative_stack_size && player.gamemode.load() == GameMode::Creative {
        let has_item = {
            let inv = player
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv.iter().any(|s| s.are_equal(&filled))
        };
        if has_item {
            return;
        }
        if player.inventory.insert_stack_anywhere(&mut filled) {
            player.sync_inventory_to_client();
        }
    } else if stack.item_count == 1 && player.gamemode.load() != GameMode::Creative {
        *stack = filled;
    } else {
        stack.decrement_unless_creative(player.gamemode.load(), 1);
        let was_added = player.inventory.insert_stack_anywhere(&mut filled);
        if was_added {
            player.sync_inventory_to_client();
        }
        if !was_added && !filled.is_empty() {
            player
                .world()
                .drop_stack(&player.position().to_block_pos(), filled);
        }
    }
}

pub(crate) fn give_filled_mob_bucket(stack: &mut ItemStack, player: &Player, bucket: ItemStack) {
    give_filled_bucket_stack(stack, player, bucket, false);
}

pub(crate) fn fill_bucket_stack(stack: &mut ItemStack, player: &Player, item: &'static Item) {
    give_filled_bucket_stack(stack, player, ItemStack::new(1, item), true);
}

fn fill_mob_bucket_stack(
    stack: &mut ItemStack,
    player: &Player,
    item: &'static Item,
    entity: &dyn EntityBase,
) {
    let mut bucket_stack = ItemStack::new(1, item);
    if let Some(custom_name) = entity.get_entity().custom_name.load().as_ref() {
        bucket_stack.set_data_component(CustomNameImpl {
            name: custom_name.clone(),
        });
    }
    if entity.get_entity().entity_type == &EntityType::SULFUR_CUBE
        && let Some(living) = entity.get_living_entity()
    {
        let body_stack = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::BODY);
        if !body_stack.is_empty() {
            bucket_stack.set_data_component(SulfurCubeContentImpl { item: body_stack });
        }
    }
    let mut nbt = NbtCompound::new();
    entity.write_nbt(&mut nbt);
    for key in [
        "id",
        "UUID",
        "Pos",
        "Motion",
        "Rotation",
        "FallDistance",
        "Dimension",
        "PortalCooldown",
    ] {
        nbt.child_tags.remove(key);
    }
    bucket_stack.set_data_component(BucketEntityDataImpl { nbt: Some(nbt) });
    give_filled_bucket_stack(stack, player, bucket_stack, true);
}

fn apply_mob_bucket_components(
    bucket_stack: &ItemStack,
    mob: &dyn EntityBase,
    player: Option<&Player>,
) {
    crate::item::items::spawn_egg::apply_entity_variant(bucket_stack, mob, player);
    if let Some(custom_name) = bucket_stack.get_data_component::<CustomNameImpl>() {
        mob.get_entity().set_custom_name(custom_name.name.clone());
    }
    if let Some(bucketable) = mob.get_mob().and_then(|mob| mob.as_bucketable()) {
        if let Some(data) = bucket_stack.get_data_component::<BucketEntityDataImpl>()
            && let Some(nbt) = &data.nbt
        {
            bucketable.load_from_bucket_tag(nbt);
        }
        bucketable.set_from_bucket(true);
        apply_sulfur_cube_content(bucket_stack, mob);
        return;
    }
    if let Some(bucket_data) = bucket_stack.get_data_component::<BucketEntityDataImpl>()
        && let Some(ref raw_nbt) = bucket_data.nbt
        && !raw_nbt.is_empty()
    {
        let mut nbt = raw_nbt.clone();
        for key in ["id", "UUID", "Pos"] {
            nbt.child_tags.remove(key);
        }
        if !nbt.is_empty() {
            let mut merged = NbtCompound::new();
            mob.write_nbt(&mut merged);
            merged.merge(&nbt);
            mob.read_nbt_non_mut(&merged);
        }
    }
    apply_sulfur_cube_content(bucket_stack, mob);
    if let Some(mob_trait) = mob.get_mob() {
        mob_trait
            .get_mob_entity()
            .persistence_required
            .store(true, Ordering::Relaxed);
    }
}

fn apply_sulfur_cube_content(bucket_stack: &ItemStack, mob: &dyn EntityBase) {
    if let Some(sulfur_content) = bucket_stack.get_data_component::<SulfurCubeContentImpl>()
        && !sulfur_content.item.is_empty()
        && let Some(living) = mob.get_living_entity()
    {
        living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&EquipmentSlot::BODY, sulfur_content.item.clone());
        if let Some(sulfur_cube) = mob
            .cast_any()
            .downcast_ref::<crate::entity::mob::sulfur_cube::SulfurCubeEntity>()
        {
            sulfur_cube.detect_body_item_change();
        }
    }
}

/// The plugin may move the player, change slots or replace the bucket while
/// deciding whether a fill or empty event may proceed.
pub(crate) struct BucketUse<'a> {
    actor: &'a Arc<Player>,
    snapshot: ItemUseSnapshot,
}

impl<'a> BucketUse<'a> {
    pub(crate) fn new(actor: &'a Arc<Player>, hand: Hand) -> Self {
        Self {
            actor,
            snapshot: ItemUseSnapshot::new(actor, hand),
        }
    }

    fn current(&self, world: &Arc<World>) -> bool {
        Arc::ptr_eq(world, self.snapshot.world())
            && self.snapshot.unchanged(self.actor)
            && world
                .get_player_by_uuid(self.actor.gameprofile.id)
                .is_some_and(|p| Arc::ptr_eq(&p, self.actor))
    }

    fn access(&self, world: &Arc<World>, target: BlockPos) -> Option<BuildAccess> {
        if !self.current(world) {
            return None;
        }
        world.item_build_access(self.actor, target)
    }

    fn clicked_access(
        &self,
        world: &Arc<World>,
        clicked: BlockPos,
        target: BlockPos,
    ) -> Option<BuildAccess> {
        let block = world.get_block_state_id_if_loaded(&clicked)?.to_block();
        if !self
            .actor
            .may_apply_item_to_block(&self.snapshot.stack, block)
        {
            return None;
        }
        self.access(world, target)
    }

    fn correct(&self, pos: BlockPos, direction: BlockDirection) {
        if Arc::ptr_eq(self.snapshot.world(), &self.actor.world())
            && self.actor.can_interact_with_block_at(&pos, 1.0)
        {
            self.actor
                .correct_clicked_blocks(pos, pos.offset(direction.to_offset()), None);
        }
        self.snapshot.correct(self.actor);
    }
}

pub(crate) fn try_pickup_fluid_at(
    world: &Arc<World>,
    block_pos: BlockPos,
    user: Option<&BucketUse<'_>>,
) -> Option<&'static Item> {
    let (block, state) = world.get_block_and_state_id(&block_pos);
    let filled = if block == &Block::POWDER_SNOW {
        &Item::POWDER_SNOW_BUCKET
    } else if block.is_waterlogged(state) || state == Block::WATER.default_state.id {
        &Item::WATER_BUCKET
    } else if state == Block::LAVA.default_state.id {
        &Item::LAVA_BUCKET
    } else {
        return None;
    };
    let access = if let Some(user) = user {
        user.clicked_access(world, block_pos, block_pos)?;
        let server = world.server.upgrade()?;
        let mut event = PlayerBucketFillEvent::new(
            user.actor.clone(),
            block_pos,
            filled.registry_key.to_string(),
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return None;
        }
        user.clicked_access(world, block_pos, block_pos)?
    } else {
        BuildAccess::Unrestricted
    };
    if block == &Block::POWDER_SNOW {
        world.break_block_guarded(
            &block_pos,
            user.map(|u| u.actor),
            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
            Some(state),
            |_| {
                user.is_none_or(|usage| usage.clicked_access(world, block_pos, block_pos).is_some())
            },
        )?;
    } else {
        let waterlogged = block.is_waterlogged(state);
        let replacement = if waterlogged {
            block.set_waterlogged(state, false)?
        } else {
            Block::AIR.default_state.id
        };
        world.set_block_with_access_if(
            &block_pos,
            replacement,
            BlockFlags::NOTIFY_ALL,
            access,
            |live| live == state,
        )?;
        if waterlogged {
            world.schedule_fluid_tick(&Fluid::WATER, block_pos, 5, TickPriority::Normal);
        }
    }
    Some(filled)
}

/// Dispensers have no player. Resolve the final destination before permissions
/// and plugin callbacks, then recheck its column and state when writing it.
fn empty_bucket_access(
    world: &Arc<World>,
    user: Option<&BucketUse<'_>>,
    clicked: BlockPos,
    target: BlockPos,
    item: &Item,
) -> Option<BuildAccess> {
    let Some(user) = user else {
        return Some(BuildAccess::Unrestricted);
    };
    user.clicked_access(world, clicked, target)?;
    let server = world.server.upgrade()?;
    let mut event =
        PlayerBucketEmptyEvent::new(user.actor.clone(), target, item.registry_key.to_string());
    server.plugin_manager.fire_blocking(&server, &mut event);
    if event.cancelled {
        return None;
    }
    user.clicked_access(world, clicked, target)
}

fn replace_from_bucket(
    world: &Arc<World>,
    user: Option<&BucketUse<'_>>,
    mut access: BuildAccess,
    clicked: BlockPos,
    pos: BlockPos,
    state: &BlockState,
    replacement: &Block,
) -> Option<()> {
    let expected = if state.is_air() || state.is_liquid() {
        state.id
    } else {
        world.break_block_guarded(
            &pos,
            user.map(|u| u.actor),
            BlockFlags::NOTIFY_ALL,
            Some(state.id),
            |_| user.is_none_or(|usage| usage.clicked_access(world, clicked, pos).is_some()),
        )?;
        if let Some(user) = user {
            // The checked block itself can now be air (e.g. replaceable snow).
            access = user.access(world, pos)?;
        }
        World::replacement_after_break(state.id)
    };
    world.set_block_with_access_if(
        &pos,
        replacement.default_state.id,
        BlockFlags::NOTIFY_ALL,
        access,
        |live| live == expected,
    )?;
    Some(())
}

const fn should_evaporate_in_nether(item: &Item, world: &World) -> bool {
    item.id != Item::LAVA_BUCKET.id
        && item.id != Item::POWDER_SNOW_BUCKET.id
        && item.id != Item::SULFUR_CUBE_BUCKET.id
        && world.dimension.water_evaporates
}

fn play_bucket_evaporation(world: &Arc<World>, position: &Vector3<f64>) {
    world.play_sound_raw(
        Sound::BlockFireExtinguish as u16,
        SoundCategory::Blocks,
        position,
        0.5,
        (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.8, 2.6),
    );
}

fn can_be_replaced_by_fluid(block: &Block, state: &BlockState) -> bool {
    block.id != Block::END_PORTAL.id
        && block.id != Block::END_GATEWAY.id
        && (state.replaceable() || !state.is_solid())
}

fn try_place_powder_snow(
    world: &Arc<World>,
    pos: BlockPos,
    direction: BlockDirection,
    user: Option<&BucketUse<'_>>,
) -> Option<BlockPos> {
    let state = world.get_block_state(&pos);
    let target_pos = if state.replaceable() {
        pos
    } else {
        pos.offset(direction.to_offset())
    };
    let target_state = world.get_block_state(&target_pos);
    if !target_state.is_air() && !target_state.is_liquid() && !target_state.replaceable() {
        return None;
    }
    let access = empty_bucket_access(world, user, pos, target_pos, &Item::POWDER_SNOW_BUCKET)?;
    replace_from_bucket(
        world,
        user,
        access,
        pos,
        target_pos,
        target_state,
        &Block::POWDER_SNOW,
    )?;
    world.play_sound(
        Sound::ItemBucketEmptyPowderSnow,
        SoundCategory::Blocks,
        &target_pos.to_f64(),
    );
    world.emit_game_event(GameEvent::FluidPlace.name(), target_pos.to_f64());
    Some(target_pos)
}

pub(crate) fn try_place_liquid(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    direction: BlockDirection,
    is_sneaking: bool,
    user: Option<&BucketUse<'_>>,
) -> Option<BlockPos> {
    if item.id == Item::SULFUR_CUBE_BUCKET.id {
        let target = pos.offset(direction.to_offset());
        empty_bucket_access(world, user, pos, target, item)?;
        return Some(target);
    }
    if item.id == Item::POWDER_SNOW_BUCKET.id {
        return try_place_powder_snow(world, pos, direction, user);
    }

    let (block, state) = world.get_block_and_state(&pos);
    let is_water = item.id != Item::LAVA_BUCKET.id;
    let can_waterlog_clicked =
        is_water && !is_sneaking && block.is_waterloggable() && !block.is_waterlogged(state.id);

    let place_pos = if can_waterlog_clicked {
        pos
    } else {
        pos.offset(direction.to_offset())
    };

    let (target_block, target_state) = world.get_block_and_state(&place_pos);
    let can_waterlog_target = is_water
        && target_block.is_waterloggable()
        && !target_block.is_waterlogged(target_state.id);
    let can_replace_target = target_state.is_air()
        || target_state.is_liquid()
        || can_be_replaced_by_fluid(target_block, target_state);

    if !can_waterlog_target && !can_replace_target {
        return None;
    }

    let access = empty_bucket_access(world, user, pos, place_pos, item)?;
    if should_evaporate_in_nether(item, world) {
        play_bucket_evaporation(world, &place_pos.to_f64());
        return Some(place_pos);
    }

    if can_waterlog_target {
        let state_id = if target_block.has_tag(&tag::Block::MINECRAFT_CAMPFIRES) {
            let mut props = sculith_data::block_properties::CampfireLikeProperties::from_state_id(
                target_state.id,
            );
            if props.lit {
                world.play_sound(
                    Sound::EntityGenericExtinguishFire,
                    SoundCategory::Blocks,
                    &place_pos.to_centered_f64(),
                );
                world.emit_game_event(GameEvent::BlockChange.name(), place_pos.to_centered_f64());
                props.lit = false;
            }
            props.waterlogged = true;
            props.to_state_id(target_block)
        } else if target_block.has_tag(&tag::Block::MINECRAFT_CANDLES) {
            let mut props = sculith_data::block_properties::CandleLikeProperties::from_state_id(
                target_state.id,
            );
            if props.lit {
                world.play_sound(
                    Sound::BlockCandleExtinguish,
                    SoundCategory::Blocks,
                    &place_pos.to_centered_f64(),
                );
                world.emit_game_event(GameEvent::BlockChange.name(), place_pos.to_centered_f64());
                props.lit = false;
            }
            props.waterlogged = true;
            props.to_state_id(target_block)
        } else {
            target_block
                .set_waterlogged(target_state.id, true)
                .unwrap_or(target_state.id)
        };
        world.set_block_with_access_if(
            &place_pos,
            state_id,
            BlockFlags::NOTIFY_ALL,
            access,
            |live| live == target_state.id,
        )?;
        world.schedule_fluid_tick(&Fluid::WATER, place_pos, 5, TickPriority::Normal);
        return Some(place_pos);
    }

    let replacement = if item.id == Item::LAVA_BUCKET.id {
        &Block::LAVA
    } else {
        &Block::WATER
    };
    replace_from_bucket(
        world,
        user,
        access,
        pos,
        place_pos,
        target_state,
        replacement,
    )?;
    Some(place_pos)
}

fn finish_empty_filled_bucket(
    world: &Arc<World>,
    bucket_stack: &ItemStack,
    place_pos: BlockPos,
    player: Option<&Player>,
) {
    let item = bucket_stack.item;
    if item.id == Item::SULFUR_CUBE_BUCKET.id {
        world.play_sound(
            get_empty_sound(item),
            SoundCategory::Neutral,
            &place_pos.to_f64(),
        );
    } else if item.id != Item::POWDER_SNOW_BUCKET.id && !should_evaporate_in_nether(item, world) {
        let sound_category = if get_mob_for_bucket(item).is_some() {
            SoundCategory::Neutral
        } else {
            SoundCategory::Blocks
        };

        world.play_sound(get_empty_sound(item), sound_category, &place_pos.to_f64());
        world.emit_game_event(GameEvent::FluidPlace.name(), place_pos.to_f64());
    } else if get_mob_for_bucket(item).is_some() && should_evaporate_in_nether(item, world) {
        world.play_sound(
            get_empty_sound(item),
            SoundCategory::Neutral,
            &place_pos.to_f64(),
        );
    }

    if let Some((entity_type, _)) = get_mob_for_bucket(item) {
        let spawn_coord = Vector3::new(
            f64::from(place_pos.0.x) + 0.5,
            f64::from(place_pos.0.y),
            f64::from(place_pos.0.z) + 0.5,
        );
        let mob = from_type(entity_type, spawn_coord, world, Uuid::new_v4());
        if mob.get_mob().and_then(|mob| mob.as_bucketable()).is_some() {
            crate::entity::mob::spawn::finalize_spawn(
                &mob,
                world,
                crate::entity::mob::spawn::EntitySpawnReason::Bucket,
                None,
            );
            apply_mob_bucket_components(bucket_stack, mob.as_ref(), player);
            let player_arc = player.and_then(|p| world.get_player_by_uuid(p.gameprofile.id));
            if world.spawn_creature(
                mob.clone(),
                crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason::Bucket,
                player_arc,
            ) && let Some(fish) = mob.get_mob().and_then(|mob| mob.as_fish())
            {
                fish.play_ambient_sound();
            }
        } else {
            apply_mob_bucket_components(bucket_stack, mob.as_ref(), player);
            world.spawn_entity(mob);
        }
        world.emit_game_event(GameEvent::EntityPlace.name(), place_pos.to_f64());
    }
}

pub(crate) fn dispense_filled_bucket_at(
    world: &Arc<World>,
    dispenser_pos: BlockPos,
    direction: BlockDirection,
    bucket_stack: &ItemStack,
) -> bool {
    let Some(place_pos) = try_place_liquid(
        world,
        bucket_stack.item,
        dispenser_pos,
        direction,
        false,
        None,
    ) else {
        return false;
    };
    finish_empty_filled_bucket(world, bucket_stack, place_pos, None);
    true
}

impl ItemBehaviour for EmptyBucketItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_rotation(&self, item: &Item, player: &Player, yaw: f32, pitch: f32) {
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos_with_rotation(player, yaw, pitch);

        let hit = world.clip(&sculith_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            sculith_world::clip::ClipBlock::Outline,
            sculith_world::clip::ClipFluid::SourceOnly,
        ));
        if hit.is_miss {
            return;
        }

        let block_pos = hit.block_pos;

        let Some(actor) = world.get_player_by_uuid(player.gameprofile.id) else {
            return;
        };
        let usage = BucketUse::new(&actor, hand);
        if !std::ptr::eq(actor.as_ref(), player) || usage.snapshot.stack.item.id != item.id {
            return;
        }
        let Some(filled_item) = try_pickup_fluid_at(&world, block_pos, Some(&usage)) else {
            usage.correct(block_pos, hit.direction);
            return;
        };
        if !usage.current(&world) {
            usage.correct(block_pos, hit.direction);
            return;
        }

        world.play_sound(
            get_fill_sound(filled_item),
            SoundCategory::Blocks,
            &block_pos.to_f64(),
        );
        world.emit_game_event(GameEvent::FluidPickup.name(), block_pos.to_f64());
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);

        let mut stack = usage.snapshot.stack;
        fill_bucket_stack(&mut stack, player, filled_item);
        player.inventory.set_stack_in_hand(hand, stack);
    }

    fn use_on_entity(&self, item: &mut ItemStack, player: &Player, entity: Arc<dyn EntityBase>) {
        let ent = entity.get_entity();
        let entity_type = ent.entity_type;
        if entity_type == &EntityType::SULFUR_CUBE && ent.age.load(Ordering::Relaxed) >= 0 {
            let world = ent.world.load();
            world.play_sound(
                Sound::ItemBucketFillSulfurCube,
                SoundCategory::Neutral,
                &ent.pos.load(),
            );
            fill_mob_bucket_stack(item, player, &Item::SULFUR_CUBE_BUCKET, entity.as_ref());
            ent.remove();
        } else if entity_type == &EntityType::GOAT && ent.age.load(Ordering::Relaxed) >= 0 {
            let world = ent.world.load();
            let sound = if let Some(goat) = entity
                .cast_any()
                .downcast_ref::<crate::entity::passive::goat::GoatEntity>(
            ) && goat.is_screaming()
            {
                Sound::EntityGoatScreamingMilk
            } else {
                Sound::EntityGoatMilk
            };
            world.play_sound(sound, SoundCategory::Neutral, &ent.pos.load());
            fill_bucket_stack(item, player, &Item::MILK_BUCKET);
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for FilledBucketItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_rotation(&self, item: &Item, player: &Player, yaw: f32, pitch: f32) {
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos_with_rotation(player, yaw, pitch);
        let hit = world.clip(&sculith_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            sculith_world::clip::ClipBlock::Outline,
            sculith_world::clip::ClipFluid::None,
        ));
        if hit.is_miss {
            return;
        }

        let pos = hit.block_pos;
        let direction = hit.direction;
        let is_sneaking = player.get_entity().is_sneaking();

        let Some(actor) = world.get_player_by_uuid(player.gameprofile.id) else {
            return;
        };
        let usage = BucketUse::new(&actor, hand);
        if !std::ptr::eq(actor.as_ref(), player) || usage.snapshot.stack.item.id != item.id {
            return;
        }
        let Some(place_pos) =
            try_place_liquid(&world, item, pos, direction, is_sneaking, Some(&usage))
        else {
            usage.correct(pos, direction);
            return;
        };
        finish_empty_filled_bucket(&world, &usage.snapshot.stack, place_pos, Some(player));
        if !usage.current(&world) {
            usage.correct(pos, direction);
            return;
        }

        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);

        if player.gamemode.load() != GameMode::Creative {
            let mut updated_stack = usage.snapshot.stack;
            give_filled_bucket_stack(
                &mut updated_stack,
                player,
                ItemStack::new(1, &Item::BUCKET),
                false,
            );
            player.inventory.set_stack_in_hand(hand, updated_stack);
        }
    }

    fn use_on_entity(&self, item: &mut ItemStack, player: &Player, entity: Arc<dyn EntityBase>) {
        if entity
            .get_mob()
            .and_then(|mob| mob.as_bucketable())
            .is_some()
        {
            return;
        }
        if item.item.id == Item::WATER_BUCKET.id {
            let entity_type = entity.get_entity().entity_type;
            let result_item = (entity_type == &EntityType::AXOLOTL)
                .then_some((&Item::AXOLOTL_BUCKET, Sound::ItemBucketFillAxolotl));

            if let Some((mob_bucket, sound)) = result_item {
                let ent = entity.get_entity();
                let world = ent.world.load();
                world.play_sound(sound, SoundCategory::Neutral, &ent.pos.load());
                fill_mob_bucket_stack(item, player, mob_bucket, entity.as_ref());
                ent.remove();
            }
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for MilkBucketItem {
    fn normal_use(&self, _item: &Item, _player: &Player) {
        // Drinking is handled by the consumable flow in the server (active hand + consumption tick).
    }

    fn get_use_duration(&self) -> i32 {
        32
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plugin::{EventHandler, api::events::EventPriority, block::block_break::BlockBreakEvent},
        server::Server,
    };
    use futures::future::BoxFuture;

    struct SwapHand;

    impl EventHandler<PlayerBucketEmptyEvent> for SwapHand {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PlayerBucketEmptyEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event
                    .player
                    .inventory
                    .set_held_item(ItemStack::new(3, &Item::EMERALD));
            })
        }
    }

    impl EventHandler<PlayerBucketFillEvent> for SwapHand {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PlayerBucketFillEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event
                    .player
                    .inventory
                    .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::DIAMOND));
            })
        }
    }

    impl EventHandler<BlockBreakEvent> for SwapHand {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if let Some(player) = &event.player {
                    let hand = if event.block == &Block::POWDER_SNOW {
                        Hand::Left
                    } else {
                        Hand::Right
                    };
                    player
                        .inventory
                        .set_stack_in_hand(hand, ItemStack::new(3, &Item::EMERALD));
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nested_break_callbacks_preserve_powder_snow_and_replaceable_plants()
    -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        server.plugin_manager.register::<BlockBreakEvent, _>(
            Arc::new(SwapHand),
            EventPriority::Normal,
            true,
        );
        let support = BlockPos::new(10, 99, 8);
        let target = support.up();
        let set = |pos, block: &Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
        };
        set(support, &Block::GRASS_BLOCK);
        set(target, &Block::DANDELION);
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::WATER_BUCKET));
        let usage = BucketUse::new(&bedrock, Hand::Right);
        assert!(
            try_place_liquid(
                &world,
                &Item::WATER_BUCKET,
                support,
                BlockDirection::Up,
                false,
                Some(&usage),
            )
            .is_none()
        );
        assert!(
            bedrock
                .inventory
                .held_item()
                .are_equal(&ItemStack::new(3, &Item::EMERALD))
        );
        assert_eq!(world.get_block(&target), &Block::DANDELION);

        set(target, &Block::POWDER_SNOW);
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::BUCKET));
        let usage = BucketUse::new(&java, Hand::Left);
        assert!(try_pickup_fluid_at(&world, target, Some(&usage)).is_none());
        assert!(
            java.inventory
                .get_stack_in_hand(Hand::Left)
                .are_equal(&ItemStack::new(3, &Item::EMERALD))
        );
        assert_eq!(world.get_block(&target), &Block::POWDER_SNOW);
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn callbacks_replacing_either_hand_do_not_write_fluids() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        server.plugin_manager.register::<PlayerBucketEmptyEvent, _>(
            Arc::new(SwapHand),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<PlayerBucketFillEvent, _>(
            Arc::new(SwapHand),
            EventPriority::Normal,
            true,
        );
        let source = BlockPos::new(10, 99, 8);
        let target = source.up();
        world.set_block_state(
            &source,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::WATER_BUCKET));
        let usage = BucketUse::new(&bedrock, Hand::Right);
        assert_eq!(
            try_place_liquid(
                &world,
                &Item::WATER_BUCKET,
                source,
                BlockDirection::Up,
                false,
                Some(&usage)
            ),
            None
        );
        assert_eq!(world.get_block(&target).id, Block::AIR.id);
        assert!(
            bedrock
                .inventory
                .held_item()
                .are_equal(&ItemStack::new(3, &Item::EMERALD))
        );

        world.set_block_state(
            &target,
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::BUCKET));
        let usage = BucketUse::new(&java, Hand::Left);
        assert!(try_pickup_fluid_at(&world, target, Some(&usage)).is_none());
        assert_eq!(
            world.get_block_state_id(&target),
            Block::WATER.default_state.id
        );
        assert!(
            java.inventory
                .get_stack_in_hand(Hand::Left)
                .are_equal(&ItemStack::new(2, &Item::DIAMOND))
        );
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    fn restricted_stack(item: &'static Item, on: &str) -> ItemStack {
        let mut predicate = NbtCompound::new();
        predicate.put_string("blocks", on.to_owned());
        let mut stack = ItemStack::new(1, item);
        stack.set_data_component(sculith_data::data_component_impl::CanPlaceOnImpl {
            predicate: sculith_nbt::tag::NbtTag::Compound(predicate),
        });
        stack
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adventure_predicates_apply_to_tools_and_the_clicked_bucket_support()
    -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        let support = BlockPos::new(8, 99, 8);
        let target = support.up();
        world.set_block_state(
            &support,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let click = |item: &mut ItemStack| {
            server
                .item_registry
                .use_on_block(
                    item,
                    &bedrock,
                    support,
                    BlockDirection::Up,
                    Vector3::new(0.5, 1.0, 0.5),
                    &Block::STONE,
                    &server,
                )
                .consumes_action()
        };
        let empty = |stack| {
            java.inventory.set_stack_in_hand(Hand::Left, stack);
            try_place_liquid(
                &world,
                &Item::WATER_BUCKET,
                support,
                BlockDirection::Up,
                false,
                Some(&BucketUse::new(&java, Hand::Left)),
            )
        };
        let fill = |stack| {
            java.inventory.set_stack_in_hand(Hand::Left, stack);
            try_pickup_fluid_at(&world, target, Some(&BucketUse::new(&java, Hand::Left)))
                .map(|item| item.id)
        };

        for mode in [GameMode::Adventure, GameMode::Spectator] {
            bedrock.gamemode.store(mode);
            java.gamemode.store(mode);
            let mut charge = ItemStack::new(2, &Item::FIRE_CHARGE);
            assert!(!click(&mut charge));
            assert_eq!(charge.item_count, 2);
            assert!(empty(ItemStack::new(1, &Item::WATER_BUCKET)).is_none());
            assert!(world.get_block_state(&target).is_air());
            world.set_block_state(
                &target,
                Block::WATER.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            assert!(fill(ItemStack::new(1, &Item::BUCKET)).is_none());
            assert_eq!(world.get_block(&target), &Block::WATER);
            world.set_block_state(&target, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        }
        assert!(!click(&mut restricted_stack(&Item::FIRE_CHARGE, "stone")));
        assert!(empty(restricted_stack(&Item::WATER_BUCKET, "stone")).is_none());
        bedrock.gamemode.store(GameMode::Adventure);
        java.gamemode.store(GameMode::Adventure);
        assert!(!click(&mut restricted_stack(&Item::FIRE_CHARGE, "dirt")));
        assert!(click(&mut restricted_stack(&Item::FIRE_CHARGE, "stone")));
        assert_eq!(world.get_block(&target), &Block::FIRE);
        world.set_block_state(&target, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        assert!(empty(restricted_stack(&Item::WATER_BUCKET, "dirt")).is_none());
        assert_eq!(
            empty(restricted_stack(&Item::WATER_BUCKET, "stone")),
            Some(target)
        );
        assert!(fill(restricted_stack(&Item::BUCKET, "stone")).is_none());
        assert_eq!(
            fill(restricted_stack(&Item::BUCKET, "water")),
            Some(Item::WATER_BUCKET.id)
        );
        assert!(world.get_block_state(&target).is_air());
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
