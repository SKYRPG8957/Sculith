use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::{
    entity::{
        EntityBase,
        player::{ItemUseSnapshot, Player},
    },
    item::{ItemBehaviour, ItemMetadata},
};
use sculith_data::{
    Block, BlockDirection, BlockState, BlockStateId,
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

use crate::block::blocks::redstone::dispenser::DispenserSlot;
use crate::plugin::api::events::player::player_bucket::{
    PlayerBucketEmptyEvent, PlayerBucketFillEvent,
};
use crate::world::World;

pub(crate) mod aquatic;
#[cfg(test)]
mod aquatic_tests;
pub(crate) mod milk;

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

pub(crate) const fn is_mob_bucket(item: &Item) -> bool {
    get_mob_for_bucket(item).is_some()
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
    record_fill(player, filled.item);
    create_filled_result(stack, player, filled, limit_creative_stack_size);
}

fn record_fill(player: &Player, item: &Item) {
    player.trigger_advancement(
        crate::entity::player::advancement::trigger::AdvancementTrigger::FilledBucket {
            item_id: item.registry_key.to_string(),
        },
    );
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
                .drop_stack(&BlockPos::floored_v(player.position()), filled);
        }
    }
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
            // Older captures wrote the Java variant ID in the bucket tag.
            // A typed component (including an explicit override) takes precedence.
            if bucket_stack.item.id == Item::AXOLOTL_BUCKET.id
                && bucket_stack
                    .get_data_component::<sculith_data::data_component_impl::AxolotlVariantImpl>()
                    .is_none()
                && let Some(id) = nbt.get_int("Variant")
            {
                mob.set_variant_name(
                    sculith_data::entity_variant::AxolotlVariant::by_id(id).name(),
                );
            }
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
    hand: Hand,
    slot: u8,
    mode: GameMode,
}

impl<'a> BucketUse<'a> {
    pub(crate) fn new(actor: &'a Arc<Player>, hand: Hand) -> Self {
        Self {
            actor,
            snapshot: ItemUseSnapshot::new(actor, hand),
            hand,
            slot: actor.inventory.get_selected_slot(),
            mode: actor.gamemode.load(),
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

#[derive(Clone, Copy)]
enum BucketSource<'a> {
    Hand(Option<&'a BucketUse<'a>>),
    Slot(&'a DispenserSlot<'a>),
}

impl<'a> BucketSource<'a> {
    const fn player(self) -> Option<&'a BucketUse<'a>> {
        match self {
            Self::Hand(user) => user,
            Self::Slot(_) => None,
        }
    }

    fn current(self) -> bool {
        match self {
            Self::Hand(_) => true,
            Self::Slot(slot) => slot.current(),
        }
    }

    fn debit(self) -> bool {
        match self {
            Self::Hand(user) => aquatic::debit(user),
            Self::Slot(slot) => slot.empty(),
        }
    }
}

fn replace_from_bucket(
    world: &Arc<World>,
    source: BucketSource<'_>,
    mut access: BuildAccess,
    clicked: BlockPos,
    pos: BlockPos,
    state: &BlockState,
    replacement: &Block,
) -> Option<()> {
    let user = source.player();
    let expected = if state.is_air() || state.is_liquid() {
        state.id
    } else {
        world.break_block_guarded(
            &pos,
            user.map(|u| u.actor),
            BlockFlags::NOTIFY_ALL,
            Some(state.id),
            |_| {
                source.current()
                    && user.is_none_or(|usage| usage.clicked_access(world, clicked, pos).is_some())
            },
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
        |live| live == expected && source.debit(),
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
        BucketSource::Hand(user),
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

pub(crate) enum BucketOutcome {
    Placed(BlockPos),
    Blocked,
    Denied,
}

struct Destination {
    clicked: BlockPos,
    support: BlockStateId,
    target: BlockPos,
    state: BlockStateId,
    waterlog: bool,
}

impl Destination {
    fn resolve(
        world: &World,
        item: &Item,
        clicked: BlockPos,
        direction: BlockDirection,
        sneaking: bool,
    ) -> Option<Self> {
        let dry = item.id == Item::SULFUR_CUBE_BUCKET.id;
        let water = !dry && item.id != Item::LAVA_BUCKET.id;
        let (block, support) = world.get_block_and_state(&clicked);
        let target = if water
            && !sneaking
            && block.is_waterloggable()
            && !block.is_waterlogged(support.id)
        {
            clicked
        } else {
            clicked.offset(direction.to_offset())
        };
        let (block, state) = world.get_block_and_state(&target);
        let waterlog = water && block.is_waterloggable() && !block.is_waterlogged(state.id);
        if !dry
            && !waterlog
            && !state.is_air()
            && !state.is_liquid()
            && !can_be_replaced_by_fluid(block, state)
        {
            return None;
        }
        Some(Self {
            clicked,
            support: support.id,
            target,
            state: state.id,
            waterlog,
        })
    }

    fn commit(
        &self,
        world: &Arc<World>,
        item: &Item,
        source: BucketSource<'_>,
        access: BuildAccess,
    ) -> Option<()> {
        if !source.current() {
            return None;
        }
        let pos = self.clicked;
        let place_pos = self.target;
        let (target_block, target_state) = BlockState::from_id_with_block(self.state);
        if item.id == Item::SULFUR_CUBE_BUCKET.id {
            return source.debit().then_some(());
        }
        if should_evaporate_in_nether(item, world) {
            if !source.debit() {
                return None;
            }
            play_bucket_evaporation(world, &place_pos.to_f64());
            return Some(());
        }
        if self.waterlog {
            let state_id = if target_block.has_tag(&tag::Block::MINECRAFT_CAMPFIRES) {
                let mut props =
                    sculith_data::block_properties::CampfireLikeProperties::from_state_id(
                        target_state.id,
                    );
                if props.lit {
                    world.play_sound(
                        Sound::EntityGenericExtinguishFire,
                        SoundCategory::Blocks,
                        &place_pos.to_centered_f64(),
                    );
                    world.emit_game_event(
                        GameEvent::BlockChange.name(),
                        place_pos.to_centered_f64(),
                    );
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
                    world.emit_game_event(
                        GameEvent::BlockChange.name(),
                        place_pos.to_centered_f64(),
                    );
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
                |live| live == target_state.id && source.debit(),
            )?;
            world.schedule_fluid_tick(&Fluid::WATER, place_pos, 5, TickPriority::Normal);
            return Some(());
        }

        let replacement = if item.id == Item::LAVA_BUCKET.id {
            &Block::LAVA
        } else {
            &Block::WATER
        };
        replace_from_bucket(
            world,
            source,
            access,
            pos,
            place_pos,
            target_state,
            replacement,
        )?;
        Some(())
    }
}

fn place_contents(
    world: &Arc<World>,
    item: &Item,
    stack: Option<&ItemStack>,
    clicked: BlockPos,
    direction: BlockDirection,
    sneaking: bool,
    source: BucketSource<'_>,
) -> BucketOutcome {
    let user = source.player();
    if !source.current() {
        return BucketOutcome::Denied;
    }
    if item.id == Item::POWDER_SNOW_BUCKET.id {
        return try_place_powder_snow(world, clicked, direction, user)
            .map_or(BucketOutcome::Blocked, BucketOutcome::Placed);
    }
    let mob = if let Some((kind, _)) = get_mob_for_bucket(item) {
        let Some(stack) = stack else {
            return BucketOutcome::Denied;
        };
        if stack.is_empty()
            || stack.item.id != item.id
            || !world.allows_entity(kind)
            || world.server.upgrade().is_some_and(|server| {
                !server.content.item(item) || !server.content.item(&Item::BUCKET)
            })
        {
            return BucketOutcome::Denied;
        }
        Some((kind, stack))
    } else {
        None
    };
    let Some(dest) = Destination::resolve(world, item, clicked, direction, sneaking) else {
        return BucketOutcome::Blocked;
    };
    let Some(access) = empty_bucket_access(world, user, clicked, dest.target, item) else {
        return BucketOutcome::Denied;
    };
    let placed = mob.map_or_else(
        || dest.commit(world, item, source, access).is_some(),
        |(kind, stack)| {
            aquatic::release(world, kind, stack, dest.target, user, || {
                // Hooks may have changed the support, the water cell, the hand or the session.
                if world.get_block_state_id_if_loaded(&clicked) != Some(dest.support)
                    || world.get_block_state_id_if_loaded(&dest.target) != Some(dest.state)
                {
                    return false;
                }
                let checked = user.map_or(Some(access), |usage| {
                    usage.clicked_access(world, clicked, dest.target)
                });
                checked.is_some_and(|current| dest.commit(world, item, source, current).is_some())
            })
        },
    );
    if placed {
        BucketOutcome::Placed(dest.target)
    } else {
        BucketOutcome::Denied
    }
}

pub(crate) fn try_place_liquid(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    direction: BlockDirection,
    is_sneaking: bool,
    user: Option<&BucketUse<'_>>,
) -> Option<BlockPos> {
    match place_contents(
        world,
        item,
        user.map(|u| &u.snapshot.stack),
        pos,
        direction,
        is_sneaking,
        BucketSource::Hand(user),
    ) {
        BucketOutcome::Placed(pos) => Some(pos),
        BucketOutcome::Blocked | BucketOutcome::Denied => None,
    }
}

fn finish_empty_filled_bucket(world: &Arc<World>, bucket_stack: &ItemStack, place_pos: BlockPos) {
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

    if get_mob_for_bucket(item).is_some() {
        world.emit_game_event(GameEvent::EntityPlace.name(), place_pos.to_f64());
    }
}

pub(crate) fn dispense_filled_bucket_at(
    world: &Arc<World>,
    dispenser_pos: BlockPos,
    direction: BlockDirection,
    bucket_stack: &ItemStack,
    slot: Option<&DispenserSlot<'_>>,
) -> BucketOutcome {
    let outcome = place_contents(
        world,
        bucket_stack.item,
        Some(bucket_stack),
        dispenser_pos,
        direction,
        false,
        slot.map_or(BucketSource::Hand(None), BucketSource::Slot),
    );
    if let BucketOutcome::Placed(pos) = outcome {
        finish_empty_filled_bucket(world, bucket_stack, pos);
    }
    outcome
}

pub(crate) const fn is_fluid_bucket(item: &Item) -> bool {
    item.id == Item::BUCKET.id
        || item.id == Item::WATER_BUCKET.id
        || item.id == Item::LAVA_BUCKET.id
        || item.id == Item::POWDER_SNOW_BUCKET.id
        || is_mob_bucket(item)
}

/// Use the exact block and face accepted by the block interaction event.
/// No second ray cast or stale copy of the held stack is written back.
pub(crate) fn use_bucket_on_block(
    player: &Arc<Player>,
    snapshot: ItemUseSnapshot,
    pos: BlockPos,
    direction: BlockDirection,
) {
    let usage = BucketUse {
        actor: player,
        snapshot,
        hand: Hand::Right,
        slot: player.inventory.get_selected_slot(),
        mode: player.gamemode.load(),
    };
    let stack = &usage.snapshot.stack;
    let cooldown = stack.get_use_cooldown();
    let group = cooldown
        .and_then(|c| c.cooldown_group.as_deref())
        .unwrap_or(stack.item.registry_key);
    if !usage.current(usage.snapshot.world()) || player.is_on_cooldown(group) {
        usage.correct(pos, direction);
        return;
    }
    let start_cooldown = cooldown.map(|c| (group.to_owned(), (c.seconds * 20.0) as i32));
    let changed = if stack.item.id == Item::BUCKET.id {
        fill_from_source(usage, pos, direction)
    } else {
        pour_contents(usage, pos, direction)
    };
    if changed && let Some((group, ticks)) = start_cooldown {
        player.start_cooldown(group, ticks);
    }
}

fn fill_from_source(usage: BucketUse<'_>, block_pos: BlockPos, direction: BlockDirection) -> bool {
    let player = usage.actor;
    let hand = usage.hand;
    let world = usage.snapshot.world();
    let Some(filled_item) = try_pickup_fluid_at(world, block_pos, Some(&usage)) else {
        usage.correct(block_pos, direction);
        return false;
    };
    if !usage.current(world) {
        usage.correct(block_pos, direction);
        return false;
    }

    world.play_sound(
        get_fill_sound(filled_item),
        SoundCategory::Blocks,
        &block_pos.to_f64(),
    );
    world.emit_game_event(GameEvent::FluidPickup.name(), block_pos.to_f64());
    player.increment_stat(StatisticCategory::Used, i32::from(Item::BUCKET.id), 1);

    let mut stack = usage.snapshot.stack;
    fill_bucket_stack(&mut stack, player, filled_item);
    player.inventory.set_stack_in_hand(hand, stack);
    true
}

fn pour_contents(usage: BucketUse<'_>, pos: BlockPos, direction: BlockDirection) -> bool {
    let player = usage.actor;
    let hand = usage.hand;
    let world = usage.snapshot.world();
    let item = usage.snapshot.stack.item;
    let is_sneaking = player.get_entity().is_sneaking();
    let Some(place_pos) = try_place_liquid(world, item, pos, direction, is_sneaking, Some(&usage))
    else {
        usage.correct(pos, direction);
        return false;
    };
    finish_empty_filled_bucket(world, &usage.snapshot.stack, place_pos);
    if get_mob_for_bucket(item).is_some() {
        // The checked water write already exchanged this exact hand.
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        if usage.mode != GameMode::Creative {
            record_fill(player, &Item::BUCKET);
            if usage.snapshot.stack.item_count > 1 {
                player.sync_inventory_to_client();
            }
        }
        return true;
    }
    if !usage.current(world) {
        usage.correct(pos, direction);
        return false;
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
        fill_from_source(usage, block_pos, hit.direction);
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
        } else if entity_type == &EntityType::GOAT {
            milk::fill(entity.as_ref(), player, item, None);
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
        let Some(actor) = world.get_player_by_uuid(player.gameprofile.id) else {
            return;
        };
        let usage = BucketUse::new(&actor, hand);
        if !std::ptr::eq(actor.as_ref(), player) || usage.snapshot.stack.item.id != item.id {
            return;
        }
        pour_contents(usage, pos, direction);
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
