mod actions;
mod placement;
mod projectiles;

use crate::block::blocks::container_loot::unpack_dispenser;
use actions::SlotUpdate;
use rand::{Rng, RngExt, rng};
use std::sync::Arc;
use std::sync::Mutex;
use uuid::Uuid;

use crate::block::blocks::carved_pumpkin::find_golem_pattern;
use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::blocks::tnt::TNTBlock;
use crate::block::blocks::wither_skull::find_wither_pattern;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, GetComparatorOutputArgs, GetScreenHandlerFactoryArgs, NormalUseArgs,
    OnNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs, PlacedArgs,
};
use crate::entity::ageable::AgeableMob;
use crate::entity::decoration::armor_stand::ArmorStandEntity;
use crate::entity::item::ItemEntity;
use crate::entity::mob::skeleton::bogged::BoggedSkeletonEntity;
use crate::entity::mob::sulfur_cube::{SulfurCubeEntity, is_swallowable_item};
use crate::entity::passive::abstract_horse::try_equip_dispenser_chest;
use crate::entity::passive::armadillo::ArmadilloEntity;
use crate::entity::passive::copper_golem::CopperGolemEntity;
use crate::entity::passive::mooshroom::MooshroomEntity;
use crate::entity::passive::sheep::SheepEntity;
use crate::entity::passive::snow_golem::SnowGolemEntity;
use crate::entity::tnt::TNTEntity;
use crate::entity::r#type::from_type;
use crate::entity::vehicle::boat::BoatEntity;
use crate::entity::vehicle::minecart::MinecartEntity;
use crate::entity::{Entity, EntityBase};
use crate::item::ItemMetadata;
use crate::item::items::boat::BoatItem;
use crate::item::items::bone_meal::BoneMealItem;
use crate::item::items::bucket::{
    BucketOutcome, FilledBucketItem, dispense_filled_bucket_at, is_mob_bucket, try_pickup_fluid_at,
};
use crate::item::items::honeycomb::try_wax_block;
use crate::item::items::ignite::ignition::Ignition;
use crate::item::items::minecart::MinecartItem;
use crate::item::items::spawn_egg::prepare_egg_mob;
use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;
use crate::world::World;

use crate::block::entities::dispenser::DispenserBlockEntity;
use sculith_data::block_properties::{
    BeeNestLikeProperties, BlockProperties, Facing, PoweredRailLikeProperties, RailLikeProperties,
    RespawnAnchorLikeProperties, SkeletonSkullLikeProperties,
};
use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::{EquippableImpl, IDSet, PotionContentsImpl};
use sculith_data::entity::{EntityType, entity_from_egg};
use sculith_data::fluid::Fluid;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::particle::Particle;
use sculith_data::potion::Potion;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::tag::{self, Taggable};
use sculith_data::translation;
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockStateId, FacingExt};
use sculith_inventory::Inventory;
use sculith_inventory::generic_container_screen_handler::create_generic_3x3;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_macros::sculith_block;
use sculith_util::math::boundingbox::{BoundingBox, EntityDimensions};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::math::wrap_degrees;
use sculith_util::text::TextComponent;
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockFlags;

struct DispenserScreenFactory(Arc<dyn Inventory>);

impl ScreenHandlerFactory for DispenserScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let handler = create_generic_3x3(sync_id, player_inventory, self.0.clone(), player);
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        sculith_macros::translate_cross!(
            translation::java::CONTAINER_DISPENSER,
            translation::bedrock::CONTAINER_DISPENSER
        )
    }
}

#[sculith_block("minecraft:dispenser")]
pub struct DispenserBlock;

type DispenserLikeProperties = sculith_data::block_properties::DispenserLikeProperties;

struct DispenseContext<'a> {
    world: &'a Arc<World>,
    position: &'a BlockPos,
    facing: Facing,
    slot: Option<usize>,
}

impl DispenseContext<'_> {
    fn source_slot<'a>(
        &'a self,
        dispenser: &'a DispenserBlockEntity,
        expected: &'a ItemStack,
    ) -> Option<DispenserSlot<'a>> {
        Some(DispenserSlot {
            world: self.world,
            dispenser,
            facing: self.facing,
            index: self.slot?,
            expected,
        })
    }
}

/// A scheduled release reads a snapshot before callbacks but only debits
/// the same stack in the same block entity on the successful world write.
pub(crate) struct DispenserSlot<'a> {
    world: &'a World,
    dispenser: &'a DispenserBlockEntity,
    facing: Facing,
    index: usize,
    expected: &'a ItemStack,
}

impl DispenserSlot<'_> {
    fn matches(&self, current: &ItemStack) -> bool {
        current.uid == self.expected.uid && current.are_equal(self.expected)
    }

    pub(crate) fn current(&self) -> bool {
        let pos = &self.dispenser.position;
        let (block, state) = self.world.get_block_and_state(pos);
        block.id == Block::DISPENSER.id
            && DispenserLikeProperties::from_state_id(state.id).facing == self.facing
            && self.world.get_block_entity(pos).is_some_and(|owner| {
                owner
                    .as_any()
                    .downcast_ref::<DispenserBlockEntity>()
                    .is_some_and(|live| std::ptr::eq(live, self.dispenser))
            })
            && self.matches(&self.dispenser.get_stack(self.index))
    }

    pub(crate) fn empty(&self) -> bool {
        self.take(Some(ItemStack::new(1, &Item::BUCKET)))
    }

    fn eject(&self) -> bool {
        self.current() && self.take(None)
    }

    // The chunk palette can be locked here. Do not query the world or wait.
    fn take(&self, remainder: Option<ItemStack>) -> bool {
        let Ok(mut slots) = self.dispenser.items.try_write() else {
            return false;
        };
        if !self.matches(&slots[self.index]) {
            return false;
        }
        if let Some(bucket) = remainder {
            if slots[self.index].item_count == 1 {
                slots[self.index] = bucket;
            } else {
                let Some(spare) = slots.iter().position(ItemStack::is_empty) else {
                    return false;
                };
                slots[spare] = bucket;
                slots[self.index].decrement(1);
            }
        } else {
            slots[self.index].decrement(1);
        }
        self.dispenser.mark_dirty();
        true
    }
}

fn triangle<R: Rng>(rng: &mut R, min: f64, max: f64) -> f64 {
    (rng.random::<f64>() - rng.random::<f64>()).mul_add(max, min)
}

const fn to_normal(facing: Facing) -> Vector3<f64> {
    match facing {
        Facing::North => Vector3::new(0., 0., -1.),
        Facing::East => Vector3::new(1., 0., 0.),
        Facing::South => Vector3::new(0., 0., 1.),
        Facing::West => Vector3::new(-1., 0., 0.),
        Facing::Up => Vector3::new(0., 1., 0.),
        Facing::Down => Vector3::new(0., -1., 0.),
    }
}

pub(super) const fn to_data3d(facing: Facing) -> i32 {
    match facing {
        Facing::North => 2,
        Facing::East => 5,
        Facing::South => 3,
        Facing::West => 4,
        Facing::Up => 1,
        Facing::Down => 0,
    }
}

const fn to_rotation16(facing: Facing) -> u8 {
    match facing {
        Facing::South | Facing::Up | Facing::Down => 0,
        Facing::West => 4,
        Facing::North => 8,
        Facing::East => 12,
    }
}

fn is_allowed_entity(
    allowed: Option<&IDSet<EntityType>>,
    entity_type: &'static EntityType,
) -> bool {
    match allowed {
        None => true,
        Some(IDSet::Tag(tag)) => entity_type.is_tagged_with(tag).unwrap_or(false),
        Some(IDSet::IDs(types)) => types.contains(&entity_type),
    }
}

fn water_bottle() -> ItemStack {
    ItemStack::new_with_component(
        1,
        &Item::POTION,
        vec![(
            DataComponent::PotionContents,
            Some(Box::new(PotionContentsImpl {
                potion_id: Some(i32::from(Potion::WATER.id)),
                custom_color: None,
                custom_effects: Vec::new(),
                custom_name: None,
            }) as Box<_>),
        )],
    )
}

fn is_water_bottle(stack: &ItemStack) -> bool {
    stack.item.id == Item::POTION.id
        && stack
            .get_data_component::<PotionContentsImpl>()
            .and_then(|contents| contents.potion_id)
            == Some(i32::from(Potion::WATER.id))
}

impl BlockBehaviour for DispenserBlock {
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        }) {
            args.player.increment_stat(
                sculith_data::statistic::StatisticCategory::Custom,
                sculith_data::statistic::CustomStatistic::InspectDispenser as i32,
                1,
            );
            args.player
                .open_handled_screen(factory.as_ref(), Some(*args.position));
        }
        BlockActionResult::Success
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        let block_entity = args.world.get_block_entity(args.position)?;
        unpack_dispenser(args.world, &block_entity, Some(args.player))?;
        let inventory = block_entity.get_inventory()?;
        Some(Box::new(DispenserScreenFactory(inventory)))
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = DispenserLikeProperties::default(args.block);
        props.facing = args.player.get_entity().get_facing().opposite();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let dispenser_block_entity = DispenserBlockEntity::new(*args.position);
        args.world
            .add_block_entity(Arc::new(dispenser_block_entity));
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let powered = block_receives_redstone_power(args.world, args.position)
            || block_receives_redstone_power(args.world, &args.position.up());

        let mut props =
            DispenserLikeProperties::from_state_id(args.world.get_block_state(args.position).id);

        if powered && !props.triggered {
            args.world.schedule_block_tick(
                args.block,
                *args.position,
                super::tick_offset(4),
                TickPriority::Normal,
            );
            props.triggered = true;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        } else if !powered && props.triggered {
            props.triggered = false;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let (_block, state) = args.world.get_block_and_state(args.position);
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            let Some(dispenser) = block_entity.as_any().downcast_ref::<DispenserBlockEntity>()
            else {
                return;
            };

            if unpack_dispenser(args.world, &block_entity, None).is_none() {
                return;
            }
            if let Some((slot_index, mut item)) = dispenser.get_random_slot() {
                let props = DispenserLikeProperties::from_state_id(state.id);
                let ctx = DispenseContext {
                    world: args.world,
                    position: args.position,
                    facing: props.facing,
                    slot: Some(slot_index),
                };
                if matches!(
                    Self::dispense(&ctx, dispenser, &mut item),
                    SlotUpdate::WriteBack
                ) {
                    dispenser.set_stack(slot_index, item);
                }
            } else {
                args.world
                    .sync_world_event(WorldEvent::SoundDispenserFail, *args.position, 0);
                args.world.emit_game_event(
                    GameEvent::BlockActivate.name(),
                    args.position.to_centered_f64(),
                );
            }
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        let actor = args.world.get_block_entity(args.position)?;
        unpack_dispenser(args.world, &actor, None)?;
        Some(crate::block::calculate_comparator_output(
            actor.get_inventory()?.as_ref(),
        ))
    }
}

impl DispenserBlock {
    fn dispense(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> SlotUpdate {
        let mut event = crate::plugin::api::events::block::block_dispense::BlockDispenseEvent::new(
            *ctx.position,
            item.item.registry_key.to_string(),
        );
        if let Some(server) = ctx.world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            ctx.world
                .sync_world_event(WorldEvent::SoundDispenserFail, *ctx.position, 0);
            return SlotUpdate::Preserve;
        }
        Self::apply_behavior(ctx, dispenser, item)
    }

    fn play_dispense_effects(ctx: &DispenseContext<'_>, sound_event: WorldEvent) {
        ctx.world.sync_world_event(sound_event, *ctx.position, 0);
        ctx.world.sync_world_event(
            WorldEvent::ParticlesShootSmoke,
            *ctx.position,
            to_data3d(ctx.facing),
        );
    }

    fn target_position(ctx: &DispenseContext<'_>) -> BlockPos {
        let facing = to_normal(ctx.facing);
        ctx.position.offset(Vector3::new(
            facing.x as i32,
            facing.y as i32,
            facing.z as i32,
        ))
    }

    fn has_room_for(
        ctx: &DispenseContext<'_>,
        spawn_pos: Vector3<f64>,
        size: &EntityDimensions,
    ) -> bool {
        let bounding_box = BoundingBox::new_from_pos(spawn_pos.x, spawn_pos.y, spawn_pos.z, size);
        ctx.world.is_space_empty(bounding_box)
            && ctx.world.get_entities_at_box(&bounding_box).is_empty()
    }

    fn dispense_boat(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<SlotUpdate> {
        let target = Self::target_position(ctx);
        let is_water = |id: u16| id == Fluid::WATER.id || id == Fluid::FLOWING_WATER.id;

        let spawn_pos = if is_water(ctx.world.get_fluid(&target).id) {
            target.to_f64()
        } else if ctx.world.get_block_state(&target).is_air()
            && is_water(ctx.world.get_fluid(&target.down()).id)
        {
            target.down().to_f64()
        } else {
            return None;
        };

        let entity_type = BoatItem::item_to_entity(item.item);
        let dimensions = EntityDimensions::new(
            entity_type.dimension[0],
            entity_type.dimension[1],
            entity_type.eye_height,
        );
        if !Self::has_room_for(ctx, spawn_pos, &dimensions) {
            return None;
        }

        let dispensed = item.copy_with_count(1);
        let facing = to_normal(ctx.facing);
        let entity = Entity::new(ctx.world.clone(), spawn_pos, entity_type);
        entity.set_rotation(facing.x.atan2(facing.z) as f32 * 57.295_776, 0.0);
        let boat = Arc::new(BoatEntity::new(entity));
        crate::item::items::spawn_egg::apply_entity_variant(&dispensed, boat.as_ref(), None);
        if !ctx.world.spawn_entity(boat) {
            return Some(SlotUpdate::Preserve);
        }
        item.decrement(1);

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
        Some(SlotUpdate::WriteBack)
    }

    fn dispense_armor_stand(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<SlotUpdate> {
        let target = Self::target_position(ctx);
        let spawn_pos = target.to_f64();
        let dimensions = EntityDimensions::new(
            EntityType::ARMOR_STAND.dimension[0],
            EntityType::ARMOR_STAND.dimension[1],
            EntityType::ARMOR_STAND.eye_height,
        );
        if !Self::has_room_for(ctx, spawn_pos, &dimensions) {
            return None;
        }

        let dispensed = item.copy_with_count(1);
        let facing = to_normal(ctx.facing);
        let entity = Entity::new(ctx.world.clone(), spawn_pos, &EntityType::ARMOR_STAND);
        entity.set_rotation(facing.x.atan2(facing.z) as f32 * 57.295_776, 0.0);

        let armor_stand = Arc::new(ArmorStandEntity::new(entity));
        crate::item::items::spawn_egg::apply_entity_variant(&dispensed, armor_stand.as_ref(), None);
        if !ctx.world.spawn_entity(armor_stand) {
            return Some(SlotUpdate::Preserve);
        }
        item.decrement(1);
        ctx.world.play_sound(
            Sound::EntityArmorStandPlace,
            SoundCategory::Blocks,
            &spawn_pos,
        );

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
        Some(SlotUpdate::WriteBack)
    }

    fn dispense_sulfur_cube_block(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target_box = BoundingBox::from_block(&Self::target_position(ctx));
        for entity in ctx.world.get_entities_at_box(&target_box) {
            let Some(sulfur_cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>() else {
                continue;
            };
            if sulfur_cube.equip_item(item) {
                item.decrement(1);
                return true;
            }
        }
        false
    }

    fn dispense_tnt(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> SlotUpdate {
        let target = Self::target_position(ctx);

        let tnt = TNTEntity::primed(ctx.world, &target, TNTEntity::DEFAULT_FUSE, None);
        let spawn_pos = tnt.get_entity().pos.load();
        if !ctx.world.spawn_entity(tnt) {
            return SlotUpdate::Preserve;
        }
        item.decrement(1);
        ctx.world
            .play_sound(Sound::EntityTntPrimed, SoundCategory::Blocks, &spawn_pos);
        ctx.world
            .emit_game_event(GameEvent::EntityPlace.name(), target.to_centered_f64());

        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        SlotUpdate::WriteBack
    }

    fn dispense_spawn_egg(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<SlotUpdate> {
        entity_from_egg(item.item.id)?;
        let entity_type = crate::item::items::spawn_egg::entity_type_from_spawn_egg_stack(item)?;

        let spawn_pos = Self::target_position(ctx).to_f64();

        let mob = from_type(entity_type, spawn_pos, ctx.world, Uuid::new_v4());
        let yaw = wrap_degrees(rng().random::<f32>() * 360.0) % 360.0;
        mob.get_entity().set_rotation(yaw, 0.0);
        // A dispenser has no acting player, matching vanilla's null `user` for this source.
        prepare_egg_mob(
            item,
            &mob,
            ctx.world,
            crate::entity::mob::spawn::EntitySpawnReason::Dispenser,
            None,
        );

        if !ctx
            .world
            .spawn_creature(mob, CreatureSpawnReason::DispenseEgg, None)
        {
            return Some(SlotUpdate::Preserve);
        }
        item.decrement(1);
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        Some(SlotUpdate::WriteBack)
    }

    fn dispense_empty_bucket(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> bool {
        let front = Self::target_position(ctx);
        let Some(filled) = try_pickup_fluid_at(ctx.world, front, None) else {
            return false;
        };

        Self::consume_with_remainder(ctx, dispenser, item, ItemStack::new(1, filled));
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }

    /// Places `stack` into the first empty slot, returning it back if every slot is occupied.
    /// The slot currently being dispensed from still holds its pre-dispense stack, so it is
    /// never considered free.
    fn add_to_first_free_slot(
        dispenser: &DispenserBlockEntity,
        stack: ItemStack,
    ) -> Option<ItemStack> {
        let mut items = dispenser
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in items.iter_mut() {
            if slot.is_empty() {
                *slot = stack;
                dispenser.mark_dirty();
                return None;
            }
        }
        Some(stack)
    }

    fn dispense_filled_bucket(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> Option<SlotUpdate> {
        let slot = ctx
            .source_slot(dispenser, item)
            .filter(|_| is_mob_bucket(item.item));
        let consumes_slot = slot.is_some();
        match dispense_filled_bucket_at(
            ctx.world,
            *ctx.position,
            ctx.facing.to_block_direction(),
            item,
            slot.as_ref(),
        ) {
            BucketOutcome::Placed(_) => {
                if !consumes_slot {
                    Self::consume_with_remainder(
                        ctx,
                        dispenser,
                        item,
                        ItemStack::new(1, &Item::BUCKET),
                    );
                }
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
                // Mob buckets consume their slot atomically with the world write.
                Some(if consumes_slot {
                    SlotUpdate::Preserve
                } else {
                    SlotUpdate::WriteBack
                })
            }
            BucketOutcome::Blocked => None,
            BucketOutcome::Denied => {
                ctx.world
                    .sync_world_event(WorldEvent::SoundDispenserFail, *ctx.position, 0);
                Some(SlotUpdate::Preserve)
            }
        }
    }

    fn try_ignite_explosive_entities(world: &Arc<World>, pos: &BlockPos) -> bool {
        let target_box = BoundingBox::from_block(pos);
        for entity in world.get_entities_at_box(&target_box) {
            let Some(sulfur_cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>() else {
                continue;
            };
            if sulfur_cube.can_explode() {
                sulfur_cube.prime_time(false);
                return true;
            }
        }
        false
    }

    fn dispense_flint_and_steel(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let front = Self::target_position(ctx);
        let front_block = ctx.world.get_block(&front);

        let ignited = if Self::try_ignite_explosive_entities(ctx.world, &front) {
            true
        } else if front_block == &Block::TNT {
            TNTBlock::prime(ctx.world, &front)
        } else {
            Ignition::ignite_block(
                |world: Arc<World>, pos: BlockPos, new_state_id: BlockStateId| {
                    world.set_block_state(&pos, new_state_id, BlockFlags::NOTIFY_ALL);
                },
                ctx.world,
                front,
                front,
                front_block,
            )
        };

        if ignited {
            // `damage_item` already consumes the tool from the stack when it breaks.
            let _ = item.damage_item(1);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            true
        } else {
            false
        }
    }

    fn dispense_bone_meal(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target = Self::target_position(ctx);
        if BoneMealItem::grow_crop(item, ctx.world, &target)
            || BoneMealItem::grow_water_plant(item, ctx.world, &target, None)
        {
            ctx.world
                .sync_world_event(WorldEvent::ParticlesAndSoundPlantGrowth, target, 15);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            true
        } else {
            false
        }
    }

    fn dispense_brush(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target_box = BoundingBox::from_block(&Self::target_position(ctx));
        for entity in ctx.world.get_entities_at_box(&target_box) {
            if entity.is_spectator() {
                continue;
            }
            let Some(armadillo) = entity.cast_any().downcast_ref::<ArmadilloEntity>() else {
                continue;
            };
            if armadillo.brush_off_scute(None, item) {
                let _ = item.damage_item(16);
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
                return true;
            }
        }
        false
    }

    fn dispense_chest(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target_box = BoundingBox::from_block(&Self::target_position(ctx));
        for entity in ctx.world.get_entities_at_box(&target_box) {
            if try_equip_dispenser_chest(entity.as_ref()) {
                item.decrement(1);
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
                return true;
            }
        }
        false
    }

    fn dispense_honeycomb(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let front = Self::target_position(ctx);
        let front_block = ctx.world.get_block(&front);

        if try_wax_block(ctx.world, front, front_block) {
            item.decrement(1);
            ctx.world
                .sync_world_event(WorldEvent::ParticlesWaxOn, front, 0);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            true
        } else {
            false
        }
    }

    fn dispense_minecart(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<SlotUpdate> {
        fn rail_is_ascending(world: &Arc<World>, pos: &BlockPos) -> Option<bool> {
            let (block, state_id) = world.get_block_and_state_id(pos);
            if !block.has_tag(&tag::Block::MINECRAFT_RAILS) {
                return None;
            }
            Some(if PoweredRailLikeProperties::handles_block_id(block.id) {
                PoweredRailLikeProperties::from_state_id(state_id)
                    .shape
                    .is_ascending()
            } else {
                RailLikeProperties::from_state_id(state_id)
                    .shape
                    .is_ascending()
            })
        }

        let target = Self::target_position(ctx);
        let height = if let Some(ascending) = rail_is_ascending(ctx.world, &target) {
            if ascending { 0.6 } else { 0.1 }
        } else if ctx.world.get_block_state(&target).is_air()
            && let Some(ascending) = rail_is_ascending(ctx.world, &target.down())
        {
            if ascending && ctx.facing != Facing::Down {
                -0.4
            } else {
                -0.9
            }
        } else {
            return None;
        };

        let entity_type = MinecartItem::item_to_entity(item.item);
        let dispensed = item.copy_with_count(1);

        let normal = to_normal(ctx.facing);
        let center = ctx.position.to_centered_f64();
        let spawn_pos = Vector3::new(
            normal.x.mul_add(1.125, center.x),
            f64::from(ctx.position.0.y) + normal.y + height,
            normal.z.mul_add(1.125, center.z),
        );

        let entity = Entity::new(ctx.world.clone(), spawn_pos, entity_type);
        let minecart = Arc::new(MinecartEntity::new(entity));
        crate::item::items::spawn_egg::apply_entity_variant(&dispensed, minecart.as_ref(), None);
        if !ctx.world.spawn_entity(minecart) {
            return Some(SlotUpdate::Preserve);
        }
        item.decrement(1);

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
        Some(SlotUpdate::WriteBack)
    }

    fn dispense_shears(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        if Self::shear_beehive(ctx, item) || Self::shear_entity_in_front(ctx, item) {
            // `damage_item` already consumes the tool from the stack when it breaks.
            let _ = item.damage_item(1);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            true
        } else {
            false
        }
    }

    fn shear_beehive(ctx: &DispenseContext<'_>, tool: &ItemStack) -> bool {
        const FULL_HONEY_LEVEL: u8 = 5;

        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);
        if !block.has_tag(&tag::Block::MINECRAFT_BEEHIVES) {
            return false;
        }

        let mut props = BeeNestLikeProperties::from_state_id(state_id);
        if props.honey_level < FULL_HONEY_LEVEL {
            return false;
        }

        ctx.world
            .play_block_sound(Sound::BlockBeehiveShear, SoundCategory::Blocks, target);
        if let Some(table) = ctx.world.get_loot_table("minecraft:harvest/beehive") {
            let params = crate::world::loot::LootContextParameters {
                world: Some(ctx.world),
                position: Some(target.to_f64()),
                block_state: Some(sculith_data::BlockState::from_id(state_id)),
                tool: Some(tool.clone()),
                ..Default::default()
            };
            for stack in
                crate::world::loot::generate_loot_from_handle(&table, rand::random(), &params)
            {
                Self::drop_at(ctx.world, target.to_centered_f64(), stack);
            }
        }

        props.honey_level = 0;
        ctx.world
            .set_block_state(&target, props.to_state_id(block), BlockFlags::NOTIFY_ALL);

        true
    }

    fn shear_entity_in_front(ctx: &DispenseContext<'_>, tool: &ItemStack) -> bool {
        let target = Self::target_position(ctx);
        let target_box = BoundingBox::from_block(&target);

        for entity in ctx.world.get_entities_at_box(&target_box) {
            if entity.is_spectator() {
                continue;
            }

            if entity.get_entity().shear_off_all_leash_connections(false) {
                return true;
            }

            if !entity.get_entity().is_alive() {
                continue;
            }

            let any = entity.cast_any();
            if let Some(sheep) = any.downcast_ref::<SheepEntity>()
                && sheep.ready_for_shearing()
            {
                sheep.shear(SoundCategory::Blocks, tool);
            } else if let Some(mooshroom) = any.downcast_ref::<MooshroomEntity>()
                && !mooshroom.is_baby()
            {
                mooshroom.shear(SoundCategory::Blocks, tool);
            } else if let Some(snow_golem) = any.downcast_ref::<SnowGolemEntity>()
                && snow_golem.ready_for_shearing()
            {
                snow_golem.shear(SoundCategory::Blocks, tool);
            } else if let Some(sulfur_cube) = any.downcast_ref::<SulfurCubeEntity>()
                && sulfur_cube.has_body_item()
            {
                sulfur_cube.shear();
            } else if let Some(copper_golem) = any.downcast_ref::<CopperGolemEntity>()
                && copper_golem.ready_for_shearing()
            {
                if !copper_golem.try_shear(SoundCategory::Blocks) {
                    return false;
                }
            } else if let Some(bogged) = any.downcast_ref::<BoggedSkeletonEntity>()
                && bogged.ready_for_shearing()
            {
                bogged.shear(SoundCategory::Blocks, tool);
            } else {
                continue;
            }

            ctx.world
                .emit_game_event(GameEvent::Shear.name(), target.to_centered_f64());
            return true;
        }

        false
    }

    fn dispense_glass_bottle(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> bool {
        const FULL_HONEY_LEVEL: u8 = 5;

        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);

        if block.has_tag(&tag::Block::MINECRAFT_BEEHIVES) {
            let mut props = BeeNestLikeProperties::from_state_id(state_id);
            if props.honey_level < FULL_HONEY_LEVEL {
                return false;
            }

            props.honey_level = 0;
            ctx.world
                .set_block_state(&target, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
            Self::consume_with_remainder(
                ctx,
                dispenser,
                item,
                ItemStack::new(1, &Item::HONEY_BOTTLE),
            );
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            return true;
        }

        let fluid = ctx.world.get_fluid(&target);
        if fluid.id == Fluid::WATER.id || fluid.id == Fluid::FLOWING_WATER.id {
            Self::consume_with_remainder(ctx, dispenser, item, water_bottle());
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            return true;
        }

        false
    }

    fn dispense_water_bottle(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> bool {
        let target = Self::target_position(ctx);
        if !ctx
            .world
            .get_block(&target)
            .has_tag(&tag::Block::MINECRAFT_CONVERTIBLE_TO_MUD)
        {
            return false;
        }

        ctx.world.spawn_particle(
            target.to_centered_f64(),
            Vector3::new(0.5, 0.5, 0.5),
            1.0,
            5,
            Particle::Splash,
        );
        ctx.world
            .play_block_sound(Sound::ItemBottleEmpty, SoundCategory::Blocks, *ctx.position);
        ctx.world
            .emit_game_event(GameEvent::FluidPlace.name(), ctx.position.to_centered_f64());
        ctx.world
            .set_block_state(&target, Block::MUD.default_state.id, BlockFlags::NOTIFY_ALL);

        Self::consume_with_remainder(ctx, dispenser, item, ItemStack::new(1, &Item::GLASS_BOTTLE));
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }

    fn dispense_glowstone(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<bool> {
        const MAX_CHARGES: u8 = 4;

        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);
        if block != &Block::RESPAWN_ANCHOR {
            return None;
        }

        let mut props = RespawnAnchorLikeProperties::from_state_id(state_id);
        if props.charges >= MAX_CHARGES {
            return Some(false);
        }

        props.charges += 1;
        let _ = item.split(1);
        ctx.world
            .set_block_state(&target, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
        ctx.world.play_block_sound(
            Sound::BlockRespawnAnchorCharge,
            SoundCategory::Blocks,
            target,
        );

        Some(true)
    }

    fn dispense_mob_head(
        ctx: &DispenseContext<'_>,
        item: &mut ItemStack,
        block: &'static Block,
    ) -> bool {
        let target = Self::target_position(ctx);

        let summons_mob = ctx.world.get_block_state(&target).is_air()
            && if block == &Block::WITHER_SKELETON_SKULL {
                find_wither_pattern(ctx.world, &target).is_some()
            } else {
                find_golem_pattern(ctx.world, &target).is_some()
            };

        if summons_mob {
            let state_id = if block == &Block::WITHER_SKELETON_SKULL {
                let mut props = SkeletonSkullLikeProperties::default(block);
                props.rotation = to_rotation16(ctx.facing);
                props.to_state_id(block)
            } else {
                block.default_state.id
            };

            let _ = item.split(1);
            ctx.world
                .set_block_state(&target, state_id, BlockFlags::NOTIFY_ALL);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        }
        summons_mob
    }

    fn dispense_equipment(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let (slot, allowed_entities, equip_sound) = {
            let Some(equippable) = item.get_data_component::<EquippableImpl>() else {
                return false;
            };
            if !equippable.dispensable {
                return false;
            }
            (
                equippable.slot,
                equippable.allowed_entities.clone(),
                equippable.equip_sound.clone(),
            )
        };

        let target_box = BoundingBox::from_block(&Self::target_position(ctx));
        let players = ctx
            .world
            .get_players_at_box(&target_box)
            .into_iter()
            .map(|player| player as Arc<dyn EntityBase>);

        for entity in ctx
            .world
            .get_entities_at_box(&target_box)
            .into_iter()
            .chain(players)
        {
            let Some(living) = entity.get_living_entity() else {
                continue;
            };
            if !living.is_alive()
                || entity.is_spectator()
                || !is_allowed_entity(allowed_entities.as_ref(), entity.get_entity().entity_type)
                || entity.get_mob().is_some_and(|mob| {
                    !mob.can_use_slot(slot) || !mob.can_dispenser_equip_into_slot(slot)
                })
            {
                continue;
            }

            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !equipment.get(slot).is_empty() {
                continue;
            }

            let stack = item.split(1);
            equipment.put(slot, stack.clone());
            drop(equipment);

            living.send_equipment_changes(&[(slot.clone(), stack)]);
            let pos = entity.get_entity().pos.load();
            ctx.world.emit_game_event(GameEvent::Equip.name(), pos);
            if let Some(mob) = entity.get_mob() {
                let mob_entity = mob.get_mob_entity();
                mob_entity.set_guaranteed_drop(slot);
                mob_entity
                    .persistence_required
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                match mob.get_equip_sound(slot) {
                    Some(sound) => ctx.world.play_sound(sound, SoundCategory::Neutral, &pos),
                    None => ctx
                        .world
                        .play_sound_event(&equip_sound, SoundCategory::Blocks, &pos),
                }
            } else {
                ctx.world
                    .play_sound_event(&equip_sound, SoundCategory::Blocks, &pos);
            }

            return true;
        }

        false
    }

    fn consume_with_remainder(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
        remainder: ItemStack,
    ) {
        item.decrement(1);
        if item.is_empty() {
            *item = remainder;
        } else if let Some(rest) = Self::add_to_first_free_slot(dispenser, remainder) {
            Self::eject_item(ctx, rest);
        }
    }

    fn drop_at(world: &Arc<World>, position: Vector3<f64>, stack: ItemStack) {
        let entity = Entity::new(world.clone(), position, &EntityType::ITEM);
        world.spawn_entity(Arc::new(ItemEntity::new(entity, stack)));
    }

    fn eject_item(ctx: &DispenseContext<'_>, stack: ItemStack) {
        Self::eject_item_if(ctx.world, ctx.position, ctx.facing, stack, || true);
    }

    pub(super) fn eject_item_if(
        world: &Arc<World>,
        source: &BlockPos,
        face: Facing,
        stack: ItemStack,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let facing = to_normal(face);
        let mut position = source.to_centered_f64().add(&(facing * 0.7));

        position.y -= match face {
            Facing::Up | Facing::Down => 0.125,
            _ => 0.15625,
        };

        let Some(entity) = world.prepare_drop_entity(position, &stack) else {
            return false;
        };
        let rd = rng().random::<f64>().mul_add(0.1, 0.2);

        let velocity = Vector3::new(
            triangle(&mut rng(), facing.x * rd, 0.017_227_5 * 6.),
            triangle(&mut rng(), 0.2, 0.017_227_5 * 6.),
            triangle(&mut rng(), facing.z * rd, 0.017_227_5 * 6.),
        );

        let item_entity = Arc::new(ItemEntity::new_with_velocity(entity, stack, velocity, 40));
        world.spawn_entity_with_init(item_entity, commit, EntityBase::init_data_tracker)
    }
}

#[cfg(test)]
mod bucket_tests;

#[cfg(test)]
mod drop_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use crate::entity::passive::abstract_horse::AbstractHorse;
    use crate::entity::passive::copper_golem::EQUIPMENT_SLOT_ANTENNA;
    use crate::entity::passive::donkey::DonkeyEntity;
    use sculith_data::data_component_impl::{
        DispenseBehaviorImpl, DispensePreset, SulfurCubeContentImpl,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    pub fn fire_dispenser(
        world: &Arc<World>,
        pos: BlockPos,
        facing: Facing,
        stack: ItemStack,
    ) -> ItemStack {
        let dispenser = DispenserBlockEntity::new(pos);
        dispenser.set_stack(0, stack);
        let mut dispensed = dispenser.get_stack(0);
        let ctx = DispenseContext {
            world,
            position: &pos,
            facing,
            slot: None,
        };
        if matches!(
            DispenserBlock::dispense(&ctx, &dispenser, &mut dispensed),
            SlotUpdate::WriteBack
        ) {
            dispenser.set_stack(0, dispensed);
        }
        dispenser.get_stack(0)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copper_antenna_dispenser_rejected_drop_preserves_tool_and_flower() -> TestResult {
        use crate::{
            net::bedrock::mixed_content_session,
            plugin::{
                BoxFuture, EventHandler, EventPriority,
                api::events::entity::item_spawn::ItemSpawnEvent,
            },
            server::Server,
        };
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Cancel(AtomicUsize);
        impl EventHandler<ItemSpawnEvent> for Cancel {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut ItemSpawnEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    self.0.fetch_add(1, Relaxed);
                    event.cancelled = true;
                })
            }
        }
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, players, client) = mixed_content_session(&root, "all").await;
        let pos = BlockPos::new(15, 100, 11);
        // A veto consumes the attempt. It must not try the next golem in the target block.
        let golems = [0.0, 0.25].map(|offset| {
            let golem = CopperGolemEntity::new(Entity::new(
                world.clone(),
                BlockPos::new(15, 100, 12).to_centered_f64() + Vector3::new(0.0, 0.0, offset),
                &EntityType::COPPER_GOLEM,
            ));
            golem
                .mob_entity
                .set_item_slot(&EQUIPMENT_SLOT_ANTENNA, ItemStack::new(1, &Item::POPPY));
            assert!(world.spawn_entity(golem.clone()));
            golem
        });
        let veto = Arc::new(Cancel(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register(veto.clone(), EventPriority::Normal, true);
        let tool = ItemStack::new(1, &Item::SHEARS);
        let output = fire_dispenser(&world, pos, Facing::South, tool.clone());
        assert_eq!(veto.0.load(Relaxed), 1);
        assert!(golems.iter().all(|golem| golem.ready_for_shearing()));
        assert!(tool.are_equal(&output));
        // An item-spawn veto also applies when the default drop is a fallback.
        let mut arrows = ItemStack::new(2, &Item::ARROW);
        arrows.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Default));
        let retained = fire_dispenser(&world, pos, Facing::South, arrows.clone());
        assert_eq!(veto.0.load(Relaxed), 2);
        assert!(retained.are_equal(&arrows));
        assert!(
            !world
                .entities
                .load()
                .iter()
                .any(|e| e.get_item_entity().is_some())
        );
        world.players.store(Arc::default());
        players[1].client.java().ok_or("no Java client")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn dispenser_uses_the_stack_preset_and_never_falls_back_after_removal() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = BlockPos::new(0, 64, 0);
        let target = BlockPos::new(0, 64, 1);
        let release = |stack| fire_dispenser(&world, pos, Facing::South, stack);
        let count = |kind: &'static EntityType| {
            world
                .get_entities_at_box(&BoundingBox::from_block(&target).expand_all(2.0))
                .iter()
                .filter(|e| e.get_entity().entity_type == kind)
                .count()
        };
        let mut arrow = ItemStack::new(2, &Item::ARROW);
        assert_eq!(
            arrow.get_data_component::<DispenseBehaviorImpl>(),
            Some(&DispenseBehaviorImpl::Named(
                DispensePreset::DefaultProjectile
            ))
        );
        arrow.remove_data_component(DataComponent::DispenseBehavior);
        assert_eq!(release(arrow.clone()).item_count, 2);
        assert_eq!(count(&EntityType::ARROW), 0);
        assert_eq!(count(&EntityType::ITEM), 0);

        arrow.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Tnt));
        assert_eq!(release(arrow).item_count, 1);
        assert_eq!(count(&EntityType::TNT), 1);
        assert_eq!(count(&EntityType::ARROW), 0);

        let mut tnt = ItemStack::new(2, &Item::TNT);
        tnt.set_data_component(DispenseBehaviorImpl::Inline(Vec::new()));
        assert_eq!(release(tnt.clone()).item_count, 2);
        tnt.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Default));
        assert_eq!(release(tnt).item_count, 1);
        assert_eq!(count(&EntityType::ITEM), 1);
        assert_eq!(count(&EntityType::TNT), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_insertion_stops_the_chain_and_only_one_item_moves() -> TestResult {
        use crate::block::entities::hopper::HopperBlockEntity;
        use sculith_data::data_component_impl::DispenseAction;
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (_server, world, players, client) =
            crate::net::bedrock::mixed_content_session(&folder, "all").await;
        let pos = BlockPos::new(7, 160, 7);
        let target = pos.up();
        world.set_block_state(
            &target,
            Block::CHEST.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let chest =
            HopperBlockEntity::get_container_at(&world, &target).ok_or("chest not installed")?;
        for slot in 0..chest.size() {
            chest.set_stack(slot, ItemStack::new(64, &Item::GRANITE));
        }
        let mut pair = ItemStack::new(2, &Item::STONE);
        pair.set_data_component(DispenseBehaviorImpl::Inline(vec![
            DispenseAction::InsertIntoContainer,
            DispenseAction::SpawnTnt,
        ]));
        let pulse = |stack| fire_dispenser(&world, pos, Facing::Up, stack);
        let tnt = || {
            world
                .get_entities_at_box(&BoundingBox::from_block(&target).expand_all(2.0))
                .iter()
                .filter(|e| e.get_entity().entity_type == &EntityType::TNT)
                .count()
        };
        assert!(pulse(pair.clone()).are_equal(&pair));
        assert_eq!(tnt(), 0);
        chest.set_stack(3, ItemStack::EMPTY.clone());
        let one = pulse(pair);
        assert_eq!(one.item_count, 1);
        assert!(chest.get_stack(3).are_equal(&one));
        assert_eq!(tnt(), 0);
        for slot in 0..chest.size() {
            chest.set_stack(slot, ItemStack::EMPTY.clone());
        }
        world.set_block_state(&target, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        assert!(pulse(one).is_empty());
        assert_eq!(tnt(), 1);
        players[1].client.java().ok_or("no Java client")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_cell_dispense_keeps_the_stack_when_the_second_cell_is_blocked() -> TestResult {
        use crate::block::blocks::{bed, vertical};
        use sculith_util::math::vector2::Vector2;
        use sculith_world::chunk::ChunkData;

        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (_server, world, players, client) =
            crate::net::bedrock::mixed_content_session(&root, "all").await;
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(15, 0))
            .or_insert_with(|| ChunkData::empty_sync(15, 0));
        // Place the foot at x=255, where a bed needs the neighboring chunk.
        let set = |pos: BlockPos, block: &'static Block| {
            world.set_block_state(&pos, block.default_state.id, BlockFlags::NOTIFY_ALL);
            assert_eq!(world.get_block_state_id(&pos), block.default_state.id);
        };
        for (z, item, block) in [
            (2, &Item::RED_BED, &Block::RED_BED),
            (5, &Item::OAK_DOOR, &Block::OAK_DOOR),
            (8, &Item::SUNFLOWER, &Block::SUNFLOWER),
        ] {
            let pos = BlockPos::new(254, 160, z);
            let first = BlockPos::new(255, 160, z);
            let other = if bed::is_bed(block) {
                BlockPos::new(256, 160, z)
            } else {
                first.up()
            };
            let mut stack = ItemStack::new(1, item);
            stack.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::ShulkerBox));
            let pulse = || fire_dispenser(&world, pos, Facing::East, stack.clone());
            if bed::is_bed(block) {
                assert!(world.get_block_state_id_if_loaded(&other).is_none());
                assert!(pulse().are_equal(&stack));
                assert!(world.get_block_state_id(&first).to_state().is_air());
                world
                    .level
                    .loaded_chunks
                    .entry(Vector2::new(16, 0))
                    .or_insert_with(|| ChunkData::empty_sync(16, 0));
            }
            set(first.down(), &Block::DIRT);
            set(other, &Block::STONE);
            assert!(pulse().are_equal(&stack));
            assert!(world.get_block_state_id(&first).to_state().is_air());
            assert_eq!(
                world.get_block_state_id(&other),
                Block::STONE.default_state.id
            );

            set(other, &Block::AIR);
            assert!(pulse().is_empty());
            let a = world.get_block_state_id(&first);
            let b = world.get_block_state_id(&other);
            assert_eq!(a.to_block(), block);
            assert_eq!(b.to_block(), block);
            if bed::is_bed(block) {
                assert!(bed::matched_halves(a, b));
                assert_eq!(bed::companion(first, a), Some(other));
                for p in [first, other] {
                    assert!(world.get_block_entity(&p).is_some());
                }
            } else {
                assert_eq!(vertical::companion(first, a), Some(other));
                assert_eq!(vertical::companion(other, b), Some(first));
            }
        }
        players[1].client.java().ok_or("no Java client")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn projectile_item_keeps_its_type_and_uses_the_selected_launch() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = BlockPos::new(7, 160, 7);
        let mut arrows = ItemStack::new(2, &Item::ARROW);
        arrows.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::FireworkRocket));
        let retained = fire_dispenser(&world, pos, Facing::East, arrows);
        assert_eq!(retained.item_count, 1);
        let entities = world.get_entities_at_box(&BoundingBox::from_block(&pos).expand_all(2.0));
        let arrow = entities
            .iter()
            .find(|e| e.get_entity().entity_type == &EntityType::ARROW)
            .ok_or("arrow not launched")?
            .get_entity();
        let offset = arrow.pos.load().x - pos.to_centered_f64().x;
        assert!((offset - 0.500_01).abs() < 1.0e-6);
        let initial = arrow.velocity.load();
        assert!(
            (initial.x - 0.5).abs() < 0.009 && initial.y.abs() < 0.009 && initial.z.abs() < 0.009
        );
        assert!(
            !entities
                .iter()
                .any(|e| e.get_entity().entity_type == &EntityType::FIREWORK_ROCKET)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_dispenser_spawns_preserve_the_stack_and_end_the_chain() -> TestResult {
        use crate::{
            net::bedrock::mixed_content_session,
            plugin::{
                BoxFuture, EventHandler, EventPriority,
                api::events::entity::entity_spawn::EntitySpawnEvent,
            },
            server::Server,
        };
        use sculith_data::data_component_impl::DispenseAction;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        struct Deny(AtomicUsize);
        impl EventHandler<EntitySpawnEvent> for Deny {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut EntitySpawnEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if [
                        EntityType::ARROW.id,
                        EntityType::TNT.id,
                        EntityType::ARMOR_STAND.id,
                    ]
                    .iter()
                    .any(|kind| event.entity_type == kind.to_string())
                    {
                        self.0.fetch_add(1, Relaxed);
                        event.cancelled = true;
                    }
                })
            }
        }
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, players, client) = mixed_content_session(&root, "all").await;
        let veto = Arc::new(Deny(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register(veto.clone(), EventPriority::Normal, true);
        let pos = BlockPos::new(15, 140, 11);
        let pulse = |stack| fire_dispenser(&world, pos, Facing::South, stack);
        let arrows = ItemStack::new(2, &Item::ARROW);
        assert!(pulse(arrows.clone()).are_equal(&arrows));
        for action in [DispenseAction::SpawnTnt, DispenseAction::PlaceArmorStand] {
            let mut stone = ItemStack::new(2, &Item::STONE);
            stone.set_data_component(DispenseBehaviorImpl::Inline(vec![
                action,
                DispenseAction::DropItem,
            ]));
            assert!(pulse(stone.clone()).are_equal(&stone));
        }
        assert_eq!(veto.0.load(Relaxed), 3);
        assert!(
            world
                .get_entities_at_box(&BoundingBox::from_block(&pos).expand_all(3.0))
                .is_empty()
        );
        players[1].client.java().ok_or("no Java client")?.close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn dispenser_sulfur_cube_swallows_tnt_primes_with_flint_and_shears() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let dispenser_pos = BlockPos::new(0, 64, 0);
        let target_pos = BlockPos::new(0, 64, 1);

        let cube = SulfurCubeEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::SULFUR_CUBE,
        ));
        cube.set_size(2, true);
        world.spawn_entity(cube.clone());

        // Dispensing TNT into an adult SulfurCube feeds TNT to the cube instead of spawning PrimedTnt
        let remaining_tnt = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(2, &Item::TNT),
        );
        assert_eq!(remaining_tnt.item_count, 1);
        assert!(cube.has_body_item());
        assert!(cube.can_explode());
        let has_primed_tnt = world
            .get_entities_at_box(&BoundingBox::from_block(&target_pos).expand_all(2.0))
            .iter()
            .any(|e| e.get_entity().entity_type == &EntityType::TNT);
        assert!(!has_primed_tnt);

        // Dispensing Shears ejects the body item from the SulfurCube and damages shears by 1
        let remaining_shears = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(1, &Item::SHEARS),
        );
        assert!(!cube.has_body_item());
        assert_eq!(remaining_shears.get_damage(), 1);

        // Dispensing TNT again and then Flint & Steel primes the SulfurCube
        let _ = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(1, &Item::TNT),
        );
        assert!(cube.can_explode());
        let remaining_flint = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(1, &Item::FLINT_AND_STEEL),
        );
        assert!(cube.is_primed());
        assert_eq!(remaining_flint.get_damage(), 1);

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn dispenser_shears_bogged_copper_golem_snow_golem_and_leash() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let dispenser_pos = BlockPos::new(10, 64, 0);
        let target_pos = BlockPos::new(10, 64, 1);

        let bogged = BoggedSkeletonEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::BOGGED,
        ));
        world.spawn_entity(bogged.clone());
        assert!(!bogged.is_sheared());
        let shears = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(1, &Item::SHEARS),
        );
        assert!(bogged.is_sheared());
        assert_eq!(shears.get_damage(), 1);
        bogged.get_entity().remove();

        let golem = CopperGolemEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::COPPER_GOLEM,
        ));
        golem
            .mob_entity
            .set_item_slot(&EQUIPMENT_SLOT_ANTENNA, ItemStack::new(1, &Item::POPPY));
        world.spawn_entity(golem.clone());
        assert!(golem.ready_for_shearing());
        let shears = fire_dispenser(&world, dispenser_pos, Facing::South, shears);
        assert!(!golem.ready_for_shearing());
        assert_eq!(shears.get_damage(), 2);

        // Leash golem to snow golem and verify shears snip the leash first before shearing pumpkin
        let snow_golem = SnowGolemEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::SNOW_GOLEM,
        ));
        world.spawn_entity(snow_golem.clone());
        snow_golem.get_entity().leash_to(golem.clone());
        assert!(snow_golem.get_entity().is_leashed());

        let shears = fire_dispenser(&world, dispenser_pos, Facing::South, shears);
        assert!(!snow_golem.get_entity().is_leashed());
        assert!(snow_golem.has_pumpkin());
        assert_eq!(shears.get_damage(), 3);

        let shears = fire_dispenser(&world, dispenser_pos, Facing::South, shears);
        assert!(!snow_golem.has_pumpkin());
        assert_eq!(shears.get_damage(), 4);

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn dispenser_chest_brush_colored_eggs_and_sulfur_cube_bucket() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let dispenser_pos = BlockPos::new(20, 64, 0);
        let target_pos = BlockPos::new(20, 64, 1);
        // A bucket can only commit its spawn while the target chunk is loaded.
        let chunk = dispenser_pos.chunk_and_chunk_relative_position().0;
        world
            .level
            .loaded_chunks
            .entry(chunk)
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(chunk.x, chunk.y));

        // Tamed donkey receives chest from dispenser
        let donkey = DonkeyEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::DONKEY,
        ));
        donkey.set_tamed(true);
        world.spawn_entity(donkey.clone());
        let remaining_chest = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(2, &Item::CHEST),
        );
        assert!(donkey.has_chest());
        assert_eq!(remaining_chest.item_count, 1);
        donkey.get_entity().remove();

        // Baby armadillo is skipped; adult armadillo is brushed and damages brush by 16
        let baby_armadillo = ArmadilloEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::ARMADILLO,
        ));
        baby_armadillo.set_baby(true);
        world.spawn_entity(baby_armadillo.clone());
        let untouched_brush = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(1, &Item::BRUSH),
        );
        assert_eq!(untouched_brush.get_damage(), 0);

        let adult_armadillo = ArmadilloEntity::new(Entity::new(
            world.clone(),
            target_pos.to_centered_f64(),
            &EntityType::ARMADILLO,
        ));
        world.spawn_entity(adult_armadillo.clone());
        let used_brush = fire_dispenser(&world, dispenser_pos, Facing::South, untouched_brush);
        assert_eq!(used_brush.get_damage(), 16);
        baby_armadillo.get_entity().remove();
        adult_armadillo.get_entity().remove();

        // Blue egg launches EggEntity carrying Item::BLUE_EGG
        let remaining_eggs = fire_dispenser(
            &world,
            dispenser_pos,
            Facing::South,
            ItemStack::new(2, &Item::BLUE_EGG),
        );
        assert_eq!(remaining_eggs.item_count, 1);
        let launched_egg = world
            .get_entities_at_box(&BoundingBox::from_block(&target_pos).expand_all(2.0))
            .into_iter()
            .find(|e| e.get_entity().entity_type == &EntityType::EGG);
        assert!(launched_egg.is_some());

        // Sulfur cube bucket spawns SulfurCube with stored body item and returns empty bucket
        let mut bucket = ItemStack::new(1, &Item::SULFUR_CUBE_BUCKET);
        bucket.set_data_component(SulfurCubeContentImpl {
            item: ItemStack::new(1, &Item::TNT),
        });
        let result_bucket = fire_dispenser(&world, dispenser_pos, Facing::South, bucket);
        assert_eq!(result_bucket.item.id, Item::BUCKET.id);
        let spawned_cube = world
            .get_entities_at_box(&BoundingBox::from_block(&target_pos).expand_all(2.0))
            .into_iter()
            .find_map(|e| {
                e.cast_any()
                    .downcast_ref::<SulfurCubeEntity>()
                    .map(|c| (c.has_body_item(), c.can_explode()))
            });
        assert_eq!(spawned_cube, Some((true, true)));

        world.level.shutdown().await;
        Ok(())
    }
}
