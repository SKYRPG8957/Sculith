//! Named dispenser presets and inline operations have the same fall-through
//! rules. Only an action that left the stack and world untouched may pass.

use super::{
    Block, BoatItem, BucketSlot, DispenseContext, DispenserBlock, DispenserBlockEntity,
    FilledBucketItem, ItemMetadata, ItemStack, MinecartItem, WorldEvent, is_swallowable_item,
    is_water_bottle,
};
use crate::block::entities::hopper::HopperBlockEntity;
use sculith_data::{
    FacingExt,
    data_component_impl::{
        DispenseAction as Action, DispenseBehaviorImpl, DispensePreset as Preset,
    },
};

pub(super) enum SlotUpdate {
    // Store the remaining stack after a successful action.
    WriteBack,
    // A failed action, a cancellation or an atomic bucket transaction.
    Preserve,
}

impl DispenserBlock {
    pub(super) fn apply_behavior(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> SlotUpdate {
        let Some(behavior) = item.get_data_component::<DispenseBehaviorImpl>().cloned() else {
            return Self::dispense_failure(ctx);
        };
        let steps: &[Action] = match behavior {
            DispenseBehaviorImpl::Inline(ref steps) => steps,
            DispenseBehaviorImpl::Named(id) => match id {
                Preset::Default => &[Action::EquipSulfurCube, Action::DropItem],
                Preset::Dropper => &[Action::InsertIntoContainer, Action::DropItem],
                Preset::Equipment => &[Action::Equip, Action::DropItem],
                Preset::Boat => &[Action::PlaceBoat, Action::DropItem],
                Preset::Minecart => &[Action::PlaceMinecart, Action::DropItem],
                Preset::ArmorStand => &[Action::PlaceArmorStand],
                Preset::EmptyBucket => &[Action::FillBucket, Action::DropItem],
                Preset::FilledBucket => &[Action::EmptyBucket, Action::DropItem],
                Preset::FlintAndSteel => &[Action::Ignite],
                Preset::BoneMeal => &[Action::GrowPlant],
                Preset::Brush => &[Action::BrushArmadillo],
                Preset::Chest => &[Action::EquipChest, Action::DropItem],
                Preset::SpawnEgg => &[Action::SpawnMob],
                Preset::Shears => &[Action::Shear],
                Preset::GlassBottle => &[Action::FillBottle, Action::DropItem],
                Preset::Potion => &[Action::ConvertToMud, Action::DropItem],
                Preset::Glowstone => &[
                    Action::ChargeRespawnAnchor,
                    Action::EquipSulfurCube,
                    Action::DropItem,
                ],
                Preset::WitherSkeletonSkull => &[Action::SpawnWither, Action::Equip],
                Preset::CarvedPumpkin => {
                    &[Action::SpawnGolem, Action::EquipSulfurCube, Action::Equip]
                }
                Preset::ShulkerBox => &[Action::PlaceBlock],
                Preset::Tnt => &[Action::EquipSulfurCube, Action::SpawnTnt],
                Preset::Honeycomb => {
                    if Self::dispense_honeycomb(ctx, item) {
                        return SlotUpdate::WriteBack;
                    }
                    &[Action::DropItem]
                }
                Preset::DefaultProjectile
                | Preset::ThrownPotion
                | Preset::FireCharge
                | Preset::FireworkRocket
                | Preset::WindCharge => {
                    return if Self::try_dispense_projectile(ctx, item, id) {
                        SlotUpdate::WriteBack
                    } else {
                        Self::dispense_failure(ctx)
                    };
                }
            },
        };
        for &action in steps {
            if let Some(result) = Self::try_action(ctx, dispenser, item, action) {
                return result;
            }
        }
        Self::dispense_failure(ctx)
    }

    fn dispense_failure(ctx: &DispenseContext<'_>) -> SlotUpdate {
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        SlotUpdate::Preserve
    }

    fn try_action(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
        action: Action,
    ) -> Option<SlotUpdate> {
        let handled = match action {
            Action::DropItem => return Some(Self::release_item(ctx, dispenser, item)),
            Action::InsertIntoContainer => {
                return Self::insert_into_container(ctx, dispenser, item);
            }
            Action::EmptyBucket => {
                if !FilledBucketItem::ids().contains(&item.item.id) {
                    return None;
                }
                return Self::dispense_filled_bucket(ctx, dispenser, item);
            }
            Action::FillBucket => Self::dispense_empty_bucket(ctx, dispenser, item),
            Action::SpawnTnt => {
                if !ctx.world.level_info.load().game_rules.tnt_explodes {
                    return Some(Self::dispense_failure(ctx));
                }
                return Some(Self::dispense_tnt(ctx, item));
            }
            Action::Equip | Action::EquipSulfurCube => {
                let equipped = if action == Action::Equip {
                    Self::dispense_equipment(ctx, item)
                } else {
                    is_swallowable_item(item) && Self::dispense_sulfur_cube_block(ctx, item)
                };
                if equipped {
                    Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
                }
                equipped
            }
            Action::ChargeRespawnAnchor => {
                if !Self::dispense_glowstone(ctx, item)? {
                    return Some(Self::dispense_failure(ctx));
                }
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
                true
            }
            Action::PlaceArmorStand => return Self::dispense_armor_stand(ctx, item),
            Action::PlaceBoat => {
                if !BoatItem::ids().contains(&item.item.id) {
                    return None;
                }
                return Self::dispense_boat(ctx, item);
            }
            Action::PlaceMinecart => {
                if !MinecartItem::ids().contains(&item.item.id) {
                    return None;
                }
                return Self::dispense_minecart(ctx, item);
            }
            Action::EquipChest => Self::dispense_chest(ctx, item),
            Action::Ignite => Self::dispense_flint_and_steel(ctx, item),
            Action::GrowPlant => Self::dispense_bone_meal(ctx, item),
            Action::BrushArmadillo => Self::dispense_brush(ctx, item),
            Action::Shear => Self::dispense_shears(ctx, item),
            Action::FillBottle => Self::dispense_glass_bottle(ctx, dispenser, item),
            Action::ConvertToMud => {
                is_water_bottle(item) && Self::dispense_water_bottle(ctx, dispenser, item)
            }
            Action::SpawnMob => return Self::dispense_spawn_egg(ctx, item),
            Action::PlaceBlock => Self::place_block(ctx, item),
            Action::SpawnGolem => Self::dispense_mob_head(ctx, item, &Block::CARVED_PUMPKIN),
            Action::SpawnWither => {
                Self::dispense_mob_head(ctx, item, &Block::WITHER_SKELETON_SKULL)
            }
        };
        handled.then_some(SlotUpdate::WriteBack)
    }

    fn release_item(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> SlotUpdate {
        let slot = ctx.bucket_slot.map(|index| BucketSlot {
            world: ctx.world,
            dispenser,
            facing: ctx.facing,
            index,
            expected: item,
        });
        // ItemSpawnEvent may veto a fallback drop. Debit only after the spawn
        // commits, or atomically inside that commit for mob buckets.
        if !Self::eject_item_if(ctx, item.copy_with_count(1), || {
            slot.as_ref().is_none_or(BucketSlot::eject)
        }) {
            return SlotUpdate::Preserve;
        }
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        if slot.is_some() {
            SlotUpdate::Preserve
        } else {
            item.decrement(1);
            SlotUpdate::WriteBack
        }
    }

    fn insert_into_container(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> Option<SlotUpdate> {
        let container =
            HopperBlockEntity::get_container_at(ctx.world, &Self::target_position(ctx))?;
        let returned = HopperBlockEntity::add_item(
            Some(dispenser),
            container.as_ref(),
            item.copy_with_count(1),
            Some(ctx.facing.to_block_direction().opposite()),
        );
        // No target permits a fallback. A present but full target stops
        // the chain, even when its next step would drop or prime the item.
        if !returned.is_empty() {
            return Some(Self::dispense_failure(ctx));
        }
        item.decrement(1);
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        Some(SlotUpdate::WriteBack)
    }
}
