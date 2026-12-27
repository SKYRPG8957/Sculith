use crate::entity::effect::MobEffect;
use crate::entity::living::LivingEntity;
use crate::plugin::api::events::raid::RaidTriggerEvent;
use crate::world::raid::Raids;
use sculith_data::statistic::CustomStatistic;
use std::sync::{Arc, PoisonError};

pub struct RaidOmenMobEffect;

impl MobEffect for RaidOmenMobEffect {
    fn should_apply_effect_tick(&self, duration: i32, _amplifier: u8) -> bool {
        duration == 1
    }

    fn apply_effect_tick(&self, living: &LivingEntity, amplifier: u8) {
        let world = living.entity.world.load_full();
        let Some(player) = world
            .get_player_by_uuid(living.entity.entity_uuid)
            .filter(|p| std::ptr::eq(&raw const p.living_entity, living))
        else {
            return;
        };
        // Claim the original village before callbacks. A command-only effect or a
        // transfer to another world has no village to start a raid in.
        let Some(pos) = player.raid_omen_position.swap(None) else {
            return;
        };
        if player.is_spectator()
            || !living.is_alive()
            || !Raids::enabled(&world)
            || !world
                .raids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .accepts_omen(&pos)
        {
            return;
        }
        let mut trigger = RaidTriggerEvent::new(pos);
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut trigger);
        }
        if trigger.cancelled
            || player.is_spectator()
            || !living.is_alive()
            || !Arc::ptr_eq(&world, &player.world())
            || !world
                .get_player_by_uuid(player.gameprofile.id)
                .is_some_and(|p| Arc::ptr_eq(&p, &player))
        {
            return;
        }
        let before_first_wave = {
            let mut raids = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
            raids
                .create_or_extend_with_omen(trigger.pos, &world, amplifier)
                .and_then(|id| raids.get(id))
                .is_some_and(|r| r.groups_spawned == 0)
        };
        if before_first_wave {
            player.increment_custom_stat(CustomStatistic::RaidTrigger, 1);
        }
    }
}

#[cfg(test)]
mod tests;
