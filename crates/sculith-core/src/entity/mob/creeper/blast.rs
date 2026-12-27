use super::CreeperEntity;
use crate::{
    entity::{
        Entity, EntityBase, area_effect_cloud::AreaEffectCloudEntity,
        lightning::LightningBoltEntity,
    },
    plugin::api::events::entity::{
        creeper_power::CreeperPowerEvent, explosion_prime::ExplosionPrimeEvent,
    },
    world::{
        Explosion, ExplosionInteraction, World,
        loot::{LootContextParameters, generate_loot_from_handle},
    },
};
use sculith_data::{damage::DamageType, entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_util::math::vector3::Vector3;
use std::sync::{Arc, atomic::Ordering};

pub(super) const IDLE: u8 = 0;
const PRIMING: u8 = 1;
const HEAD_AVAILABLE: u8 = 2;
const DETONATED: u8 = 3;

fn present(actor: &Entity, world: &Arc<World>) -> bool {
    actor.is_alive()
        && Arc::ptr_eq(&actor.world.load_full(), world)
        && world.allows_entity(actor.entity_type)
        && world
            .get_entity_by_id(actor.entity_id)
            .is_some_and(|live| std::ptr::eq(live.get_entity(), actor))
}

impl CreeperEntity {
    pub(super) fn can_prime(&self, world: &Arc<World>) -> bool {
        let living = &self.mob_entity.living_entity;
        living.is_alive() && !living.dead.load(Ordering::Acquire) && present(&living.entity, world)
    }

    pub(super) fn try_charge(&self, lightning: &LightningBoltEntity) {
        let actor = self.get_entity();
        let world = actor.world.load_full();
        let bolt = lightning.get_entity();
        if self.is_charged()
            || !self.can_prime(&world)
            || !Arc::ptr_eq(&bolt.world.load_full(), &world)
        {
            return;
        }
        if let Some(server) = world.server.upgrade() {
            let mut event = CreeperPowerEvent::new(
                actor.entity_id,
                Some(bolt.entity_id),
                "lightning".to_owned(),
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled || !self.can_prime(&world) {
                return;
            }
        }
        self.set_charged(true);
    }

    pub fn explode(&self) {
        let actor = self.get_entity();
        let world = actor.world.load_full();
        if !self.can_prime(&world)
            || self
                .blast_state
                .compare_exchange(IDLE, PRIMING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let origin = actor.pos.load();
        if self.try_blast(&world, origin) {
            self.blast_state.store(DETONATED, Ordering::Release);
            if present(actor, &world) {
                self.spawn_effect_cloud(&world, origin);
                actor.remove();
            }
        } else {
            if self.can_prime(&world) {
                self.current_fuse_time.store(0, Ordering::Relaxed);
                self.last_fuse_time.store(0, Ordering::Relaxed);
                self.set_ignited(false);
                self.set_fuse_speed(-1);
            }
            self.blast_state.store(IDLE, Ordering::Release);
        }
    }

    fn try_blast(&self, world: &Arc<World>, origin: Vector3<f64>) -> bool {
        let actor = self.get_entity();
        let charged = self.is_charged();
        let unchanged =
            || self.can_prime(world) && self.is_charged() == charged && actor.pos.load() == origin;
        let radius = self.get_explosion_radius() as f32 * if charged { 2.0 } else { 1.0 };
        let mut prime = ExplosionPrimeEvent::new(actor.entity_id, radius, false);
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut prime);
        }
        // Bound modified radii by the powered form of the largest saved ExplosionRadius byte.
        if prime.cancelled
            || !(0.0..=2.0 * f32::from(i8::MAX)).contains(&prime.radius)
            || !unchanged()
        {
            return false;
        }
        let blast = Explosion::new(
            prime.radius,
            origin,
            world.get_block_interaction(ExplosionInteraction::Mob),
        )
        .with_source(self);
        world.try_run_explosion(&blast, || {
            if !unchanged()
                || self
                    .mob_entity
                    .living_entity
                    .dead
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                return false;
            }
            self.blast_state.store(
                if charged { HEAD_AVAILABLE } else { DETONATED },
                Ordering::Release,
            );
            true
        })
    }

    fn spawn_effect_cloud(&self, world: &Arc<World>, origin: Vector3<f64>) {
        if !world.allows_entity(&EntityType::AREA_EFFECT_CLOUD) {
            return;
        }
        let effects = self
            .mob_entity
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|effect| {
                (
                    effect.effect_type,
                    effect.duration,
                    effect.amplifier,
                    effect.ambient,
                    effect.show_particles,
                    effect.show_icon,
                )
            })
            .collect::<Vec<_>>();
        if effects.is_empty() {
            return;
        }
        // The empty lingering stack selects uniform potency. The cloud itself quarters durations.
        let cloud = AreaEffectCloudEntity::create(
            Entity::new(world.clone(), origin, &EntityType::AREA_EFFECT_CLOUD),
            ItemStack::new(0, &Item::LINGERING_POTION),
            effects,
            300,
            2.5,
            20,
            10,
            -0.5,
            0,
        );
        world.spawn_entity_with_init(
            cloud,
            || present(self.get_entity(), world),
            EntityBase::init_data_tracker,
        );
    }

    pub(super) fn try_drop_head(&self, killed: &dyn EntityBase) {
        if self.blast_state.load(Ordering::Acquire) != HEAD_AVAILABLE {
            return;
        }
        let actor = self.get_entity();
        let victim = killed.get_entity();
        let world = actor.world.load_full();
        let eligible = || {
            self.is_charged()
                && killed.should_drop_loot()
                && present(actor, &world)
                && present(victim, &world)
                && killed.get_living_entity().is_some_and(|living| {
                    living.dead.load(Ordering::Acquire)
                        && living.get_last_damage_source()
                            == Some((DamageType::PLAYER_EXPLOSION, actor.entity_id))
                })
        };
        if !eligible() {
            return;
        }
        let Some(table) = world.get_loot_table("minecraft:charged_creeper/root") else {
            return;
        };
        let context = LootContextParameters {
            world: Some(&world),
            this_entity: Some(killed),
            killer_entity: Some(self),
            direct_killer_entity: Some(self),
            position: Some(victim.pos.load()),
            damage_type: Some(DamageType::PLAYER_EXPLOSION),
            ..Default::default()
        };
        // An ineligible victim or a vetoed item spawn must not consume the single head.
        let Some(stack) = generate_loot_from_handle(&table, rand::random(), &context)
            .into_iter()
            .next()
        else {
            return;
        };
        world.try_drop_stack(&victim.block_pos.load(), stack.copy_with_count(1), || {
            eligible()
                && self
                    .blast_state
                    .compare_exchange(
                        HEAD_AVAILABLE,
                        DETONATED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
        });
    }
}
