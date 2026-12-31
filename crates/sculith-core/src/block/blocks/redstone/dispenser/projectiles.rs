use super::{
    DispenseContext, DispenserBlock, Entity, EntityBase, EntityType, Item, ItemStack, Vector3,
    WorldEvent, to_normal,
};
use crate::entity::projectile::{
    ThrownItemEntity,
    arrow::{ArrowEntity, ArrowPickup},
    egg::EggEntity,
    experience_bottle::ExperienceBottleEntity,
    firework_rocket::FireworkRocketEntity,
    launch_velocity,
    lingering_potion::LingeringPotionEntity,
    owner::ProjectileOwner,
    small_fireball::SmallFireballEntity,
    snowball::SnowballEntity,
    splash_potion::SplashPotionEntity,
    wind_charge::{WIND_CHARGE_GRAVITY, WindChargeEntity},
};
use sculith_data::data_component_impl::DispensePreset;
use std::sync::Arc;

struct Shot {
    scale: f64,
    lift: f64,
    power: f64,
    uncertainty: f64,
    sound: WorldEvent,
}

impl Shot {
    // The preset controls the muzzle and initial motion. The item controls
    // the entity and its payload, even when those defaults were overridden.
    fn for_preset(preset: DispensePreset) -> Option<Self> {
        let regular = Self {
            scale: f64::from(0.7f32),
            lift: 0.1,
            power: 1.1,
            uncertainty: 6.0,
            sound: WorldEvent::SoundDispenserProjectileLaunch,
        };
        Some(match preset {
            DispensePreset::DefaultProjectile => regular,
            DispensePreset::ThrownPotion => Self {
                power: 1.375,
                uncertainty: 3.0,
                ..regular
            },
            DispensePreset::FireCharge | DispensePreset::WindCharge => Self {
                scale: 1.0,
                lift: 0.0,
                power: 1.0,
                uncertainty: 6.666_666_5,
                sound: if preset == DispensePreset::WindCharge {
                    WorldEvent::SoundWindChargeShoot
                } else {
                    WorldEvent::SoundBlazeFireball
                },
            },
            DispensePreset::FireworkRocket => Self {
                scale: 0.500_009_999_999_747_4,
                lift: 0.0,
                power: 0.5,
                uncertainty: 1.0,
                sound: WorldEvent::SoundFireworkShoot,
            },
            _ => return None,
        })
    }

    fn origin(&self, ctx: &DispenseContext<'_>) -> Vector3<f64> {
        ctx.position
            .to_centered_f64()
            .add(&(to_normal(ctx.facing) * self.scale))
            .add_raw(0.0, self.lift, 0.0)
    }
}

fn projectile(
    ctx: &DispenseContext<'_>,
    origin: Vector3<f64>,
    stack: &ItemStack,
) -> Option<Arc<dyn EntityBase>> {
    let id = stack.item.id;
    let new = |kind: &'static EntityType| Entity::new(ctx.world.clone(), origin, kind);
    let one = || stack.copy_with_count(1);
    if id == Item::ARROW.id || id == Item::TIPPED_ARROW.id || id == Item::SPECTRAL_ARROW.id {
        let arrow_stack = one();
        let entity = new(ArrowEntity::entity_type_for_item(stack.item));
        let arrow = ArrowEntity::new_with_item(entity, None, &arrow_stack, ArrowPickup::Allowed);
        arrow.apply_on_projectile_spawned(&arrow_stack);
        Some(Arc::new(arrow))
    } else if id == Item::SNOWBALL.id {
        Some(Arc::new(SnowballEntity::new(new(&EntityType::SNOWBALL))))
    } else if id == Item::EGG.id || id == Item::BLUE_EGG.id || id == Item::BROWN_EGG.id {
        let egg = EggEntity::new(new(&EntityType::EGG));
        egg.set_item_stack(one());
        Some(Arc::new(egg))
    } else if id == Item::SPLASH_POTION.id {
        let potion = SplashPotionEntity::new(new(&EntityType::SPLASH_POTION));
        potion.set_item_stack(one());
        Some(Arc::new(potion))
    } else if id == Item::LINGERING_POTION.id {
        let potion = LingeringPotionEntity::new(new(&EntityType::LINGERING_POTION));
        potion.set_item_stack(one());
        Some(Arc::new(potion))
    } else if id == Item::FIRE_CHARGE.id {
        Some(Arc::new(SmallFireballEntity::new(new(
            &EntityType::SMALL_FIREBALL,
        ))))
    } else if id == Item::WIND_CHARGE.id {
        let thrown = ThrownItemEntity {
            entity: new(&EntityType::WIND_CHARGE),
            owner: ProjectileOwner::none(),
            gravity: WIND_CHARGE_GRAVITY,
        };
        Some(Arc::new(WindChargeEntity::new_normal(thrown)))
    } else if id == Item::FIREWORK_ROCKET.id {
        let rocket = FireworkRocketEntity::new_with_stack(new(&EntityType::FIREWORK_ROCKET), one());
        rocket.set_shot_at_angle(true);
        Some(Arc::new(rocket))
    } else if id == Item::EXPERIENCE_BOTTLE.id {
        let bottle = ExperienceBottleEntity::new(new(&EntityType::EXPERIENCE_BOTTLE));
        bottle.set_item_stack(one());
        Some(Arc::new(bottle))
    } else {
        None
    }
}

impl DispenserBlock {
    pub(super) fn try_dispense_projectile(
        ctx: &DispenseContext<'_>,
        item: &mut ItemStack,
        preset: DispensePreset,
    ) -> bool {
        let Some(shot) = Shot::for_preset(preset) else {
            return false;
        };
        let Some(actor) = projectile(ctx, shot.origin(ctx), item) else {
            return false;
        };
        launch_velocity(
            actor.get_entity(),
            to_normal(ctx.facing),
            shot.power,
            shot.uncertainty,
        );
        if !ctx.world.spawn_entity(actor) {
            return false;
        }
        item.decrement(1);
        Self::play_dispense_effects(ctx, shot.sound);
        true
    }
}
