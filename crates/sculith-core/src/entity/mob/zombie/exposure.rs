use super::{ConversionParams, ConversionTracker, EntitySpawnReason, Mob, ZombieEntityBase};
use crate::entity::{Entity, mob::conversion::convert_single, r#type::from_type};
use crate::plugin::api::events::entity::entity_transform::EntityTransformEvent;
use sculith_data::{
    entity::EntityType,
    tag::{self, Taggable},
    tracked_data::zombie::{DATA_DROWNED_CONVERSION_ID, DATA_FROSTBITE_CONVERSION_ID},
    world::WorldEvent,
};
use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag;
use std::sync::{Arc, TryLockError};
use uuid::Uuid;

pub(super) fn trackers(entity: &Entity) -> (Option<ConversionTracker>, Option<ConversionTracker>) {
    let Some(server) = entity.world.load().server.upgrade() else {
        return (None, None);
    };
    let source = entity.entity_type;
    if !server.content.entity(source) {
        return (None, None);
    }
    // A server resolves its content once. Disabled targets must never start
    // counting down, including when the source was restored from a full pack.
    let (water, snow) = if source == &EntityType::ZOMBIE {
        (
            server.content.entity(&EntityType::DROWNED),
            server.content.entity(&EntityType::FROSTBITE),
        )
    } else {
        let can_return = server.content.entity(&EntityType::ZOMBIE);
        (
            can_return && (source == &EntityType::FROSTBITE || source == &EntityType::HUSK),
            can_return && (source == &EntityType::DROWNED || source == &EntityType::HUSK),
        )
    };
    (
        water.then(|| {
            ConversionTracker::new(
                DATA_DROWNED_CONVERSION_ID,
                "InWaterTime",
                600,
                "DrownedConversionTime",
                300,
            )
        }),
        snow.then(|| {
            ConversionTracker::new(
                DATA_FROSTBITE_CONVERSION_ID,
                "FreezingTime",
                140,
                "FrostbiteConversionTime",
                300,
            )
        }),
    )
}

impl ZombieEntityBase {
    // Undead damage immunity and the Freezing effect are independent of this
    // powder snow check. Contention must neither bypass armor nor erase progress.
    pub(super) fn exposed_to_snow(&self) -> Option<bool> {
        let living = &self.mob_entity.living_entity;
        if !living.entity.is_in_powder_snow() {
            return Some(false);
        }
        let equipment = match living.entity_equipment.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        let protected = equipment.equipment.iter().any(|(slot, stack)| {
            slot.is_armor_slot()
                && !stack.is_empty()
                && stack
                    .item
                    .has_tag(&tag::Item::MINECRAFT_FREEZE_IMMUNE_WEARABLES)
        });
        Some(!protected)
    }

    #[must_use]
    pub fn is_freezing_converting(&self) -> bool {
        self.freezing
            .as_ref()
            .is_some_and(ConversionTracker::is_converting)
    }

    // Java exposes each countdown. Bedrock shares the conversion flags, so
    // stopping either tracker must leave the other one's animation intact.
    pub(super) fn sync_conversion_flags(&self) {
        if self.drowning.is_none() && self.freezing.is_none() {
            return;
        }
        let entity = &self.mob_entity.living_entity.entity;
        // BDS sets bits 55 and 40 for snow and water. Bit 12 is the villager cure.
        let flags = (1i64 << entity_data_flag::TRANSFORMING) | (1i64 << entity_data_flag::SHAKING);
        let active = self.is_under_water_converting() || self.is_freezing_converting();
        if entity.update_bedrock_base_flags(flags, active) {
            entity.send_bedrock_flags_to_watchers();
        }
    }

    /// Converts after continuous immersion at eye height.
    pub fn tick_drowning(&self, mob: &dyn Mob, target: &'static EntityType, sound: WorldEvent) {
        if let Some(tracker) = &self.drowning {
            self.tick_exposure(mob, tracker, target, sound, "drowned", || {
                Some(mob.get_entity().is_submerged_in_water())
            });
        }
    }

    pub(super) fn tick_freezing(
        &self,
        mob: &dyn Mob,
        target: &'static EntityType,
        sound: WorldEvent,
    ) {
        if let Some(tracker) = &self.freezing {
            self.tick_exposure(mob, tracker, target, sound, "frozen", || {
                self.exposed_to_snow()
            });
        }
    }

    fn tick_exposure(
        &self,
        mob: &dyn Mob,
        tracker: &ConversionTracker,
        target: &'static EntityType,
        sound: WorldEvent,
        reason: &str,
        exposed: impl Fn() -> Option<bool>,
    ) {
        let Some(afflicted) = exposed() else {
            return;
        };
        let was_converting = tracker.is_converting();
        tracker.tick(mob, afflicted, || {
            self.convert_after_exposure(mob, target, sound, reason, || {
                tracker.awaiting_transfer() && exposed() == Some(true)
            });
        });
        if was_converting != tracker.is_converting() {
            self.sync_conversion_flags();
        }
    }

    fn convert_after_exposure(
        &self,
        mob: &dyn Mob,
        target: &'static EntityType,
        sound: WorldEvent,
        reason: &str,
        still_exposed: impl Fn() -> bool,
    ) {
        let source = mob.get_entity();
        let world = source.world.load_full();
        let pos = source.pos.load();
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let registered = || {
            world
                .get_entity_by_id(source.entity_id)
                .is_some_and(|actor| std::ptr::eq(actor.get_entity(), source))
        };
        if !server.content.entity(source.entity_type)
            || !server.content.entity(target)
            || !registered()
        {
            return;
        }
        let replacement = from_type(target, pos, &world, Uuid::new_v4());
        let Some(next) = replacement.get_mob() else {
            return;
        };
        let Some(zombie) = next.as_zombie() else {
            return;
        };
        let unchanged = || {
            !source.is_removed()
                && !self.mob_entity.living_entity.is_dead_or_dying()
                && !self.mob_entity.is_no_ai()
                && source.pos.load() == pos
                && Arc::ptr_eq(&source.world.load_full(), &world)
        };
        if server
            .plugin_manager
            .fire_blocking_lazy(&server, || {
                EntityTransformEvent::new(
                    source.entity_id,
                    next.get_entity().entity_id,
                    reason.to_owned(),
                )
            })
            .is_some_and(|event| event.cancelled)
            || !unchanged()
            || !still_exposed()
        {
            return;
        }

        // Both hooks inspect a live source. Claim it before moving any stacks,
        // then initialize the replacement outside the world placement guard.
        let mut holder = None;
        let accepted = world.spawn_entity_with_init(
            replacement.clone(),
            || {
                if !registered() || !unchanged() || !still_exposed() {
                    return false;
                }
                holder = source.get_leash_holder();
                world.remove_entity_into(mob, |claim| {
                    if unchanged() {
                        claim();
                    }
                })
            },
            |actor| {
                convert_single(mob, next, ConversionParams::single(true, true));
                if self.can_break_doors() {
                    zombie.set_can_break_doors(true, next);
                }
                let local = zombie.difficulty_here(&world).special_multiplier;
                zombie.handle_attributes(next, local, EntitySpawnReason::Conversion);
                EntitySpawnReason::Conversion.record_origin(actor);
                actor.init_data_tracker();
            },
        );
        if !accepted {
            return;
        }
        let converted = replacement.get_entity();
        if let Some(holder) = holder {
            converted.attach_leash(&holder);
        }
        if !converted.is_silent() {
            world.sync_world_event(sound, converted.block_pos.load(), 0);
            world.play_bedrock_zombie_conversion(sound, source, self.is_baby());
        }
    }
}

#[cfg(test)]
mod tests;
