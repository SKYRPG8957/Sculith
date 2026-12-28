use super::*;
use crate::entity::{
    living::EffectSource, mob::Mob, passive::axolotl::AxolotlEntity,
    projectile::lingering_potion::LingeringPotionEntity,
};
use crate::item::potion::PotionContents;
use crate::net::bedrock::mixed_block_session;
use sculith_data::{
    BlockDirection,
    block_properties::{CampfireLikeProperties, CandleLikeProperties},
    effect::StatusEffect,
    item::Item,
};

type Check = Result<(), Box<dyn std::error::Error>>;
const CENTER: BlockPos = BlockPos::new(8, 65, 8);

fn hit() -> ProjectileHit {
    ProjectileHit::Block {
        pos: CENTER.down(),
        face: BlockDirection::Up,
        hit_pos: Vector3::new(8.5, 65.0, 8.5),
        normal: Vector3::new(0.0, 1.0, 0.0),
        world_border: false,
    }
}

fn stack(item: &'static Item, potion: &Potion) -> ItemStack {
    let mut stack = ItemStack::new(1, item);
    stack.set_data_component(PotionContentsImpl {
        potion_id: Some(i32::from(potion.id)),
        custom_color: None,
        custom_effects: Vec::new(),
        custom_name: None,
    });
    stack
}

#[tokio::test]
async fn splash_uses_box_distance_projectile_age_and_two_blocks_of_vertical_reach() -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (_server, world, players, client) = mixed_block_session(&folder).await;
    let center = hit().hit_pos();
    let projectile = Entity::new(world.clone(), center, &EntityType::SPLASH_POTION);
    let potion = SplashPotionEntity::new(projectile);
    let mut speed = stack(&Item::SPLASH_POTION, &Potion::SWIFTNESS);
    speed.set_data_component(PotionDurationScaleImpl { scale: 0.5 });
    potion.set_item_stack(speed);

    for (i, player) in players.iter().enumerate() {
        let upstairs = &players[1 - i];
        upstairs.get_entity().set_pos(center.add_raw(0.0, 3.0, 0.0));
        let living = &player.living_entity;
        // A two-block gap between the boxes, independent of player width.
        let actor = player.get_entity();
        let width = f64::from(actor.entity_dimension.load().width);
        let edge = potion.get_entity().bounding_box.load().max.x;
        actor.set_pos(Vector3::new(edge + 2.0 + width * 0.5, center.y, center.z));
        for (age, ticks) in [(0, 900), (8, 1035)] {
            potion.get_entity().tick_count.store(age, Relaxed);
            potion.on_hit(hit());
            let speed = living.get_effect(&StatusEffect::SPEED).ok_or("no speed")?;
            assert_eq!(speed.duration, ticks);
            assert!(living.remove_effect(&StatusEffect::SPEED));
            assert!(!upstairs.living_entity.has_effect(&StatusEffect::SPEED));
        }
        actor.set_pos(center);
        potion.on_hit(ProjectileHit::Entity {
            entity: player.clone(),
            hit_pos: center,
            normal: Vector3::default(),
        });
        assert_eq!(
            living.get_effect(&StatusEffect::SPEED).map(|e| e.duration),
            Some(1800)
        );
        assert!(living.remove_effect(&StatusEffect::SPEED));
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn splash_rounds_before_the_twenty_tick_cutoff_and_keeps_infinite_effects() -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (_server, world, players, client) = mixed_block_session(&folder).await;
    for player in &players {
        let living = &player.living_entity;
        let source = EffectSource {
            direct: player.as_ref(),
            owner: None,
        };
        for (input, expected) in [(40, None), (41, Some(21)), (-1, Some(-1))] {
            PotionContents::apply_splash_to(
                living,
                &[(&StatusEffect::SPEED, input, 0, false, true, true)],
                0.5,
                1.0,
                source,
            );
            assert_eq!(
                living.get_effect(&StatusEffect::SPEED).map(|e| e.duration),
                expected
            );
            living.remove_effect(&StatusEffect::SPEED);
        }
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn both_water_bottles_extinguish_nearby_actors_and_douse_the_struck_face() -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (_server, world, players, client) = mixed_block_session(&folder).await;
    let center = hit().hit_pos();
    let axolotl = AxolotlEntity::new(Entity::new(world.clone(), center, &EntityType::AXOLOTL));
    let gills = axolotl.get_entity();
    world.add_entity_silent(axolotl.clone());
    assert_eq!(gills.air_supply.load(Relaxed), 6000);
    axolotl.base_tick();
    assert_eq!(gills.air_supply.load(Relaxed), 5999);

    let flags = BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE;
    let mut candle = CandleLikeProperties::default(&Block::CANDLE);
    candle.lit = true;
    let lit = candle.to_state_id(&Block::CANDLE);
    for (i, player) in players.iter().enumerate() {
        let nearby = player.get_entity();
        let far = players[1 - i].get_entity();
        nearby.set_pos(center);
        far.set_pos(center.add_raw(4.0, 0.0, 0.0));
        for target in &players {
            target.set_on_fire_for_ticks(120);
            target.get_entity().set_on_fire(true);
        }
        gills.set_air_supply(if i == 0 { 300 } else { 5900 });
        world.set_block_state(&CENTER.down(), Block::CAMPFIRE.default_state.id, flags);
        world.set_block_state(&CENTER.north().down(), Block::STONE.default_state.id, flags);
        world.set_block_state(&CENTER.north(), lit, flags);
        world.set_block_state(&CENTER.south().down(), Block::STONE.default_state.id, flags);
        world.set_block_state(&CENTER.south(), Block::FIRE.default_state.id, flags);
        if i == 0 {
            let projectile = Entity::new(world.clone(), center, &EntityType::SPLASH_POTION);
            let splash = SplashPotionEntity::new(projectile);
            splash.set_item_stack(stack(&Item::SPLASH_POTION, &Potion::WATER));
            splash.on_hit(hit());
        } else {
            let projectile = Entity::new(world.clone(), center, &EntityType::LINGERING_POTION);
            let lingering = LingeringPotionEntity::new(projectile);
            lingering.set_item_stack(stack(&Item::LINGERING_POTION, &Potion::WATER));
            lingering.on_hit(hit());
        }
        assert_eq!(nearby.fire_ticks.load(Relaxed), 0);
        assert!(!nearby.is_on_fire());
        assert!(far.is_on_fire());
        assert_eq!(gills.air_supply.load(Relaxed), [2100, 6000][i]);
        let (campfire, state) = world.get_block_and_state(&CENTER.down());
        assert_eq!(campfire, &Block::CAMPFIRE);
        assert!(!CampfireLikeProperties::from_state_id(state.id).lit);
        let (block, state) = world.get_block_and_state(&CENTER.north());
        assert_eq!(block, &Block::CANDLE);
        assert!(!CandleLikeProperties::from_state_id(state.id).lit);
        assert_eq!(world.get_block(&CENTER.south()), &Block::AIR);
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lingering_potion_tracks_the_owner_and_refreshes_at_ticks_ten_and_thirty() -> Check {
    use crate::entity::area_effect_cloud::AreaEffectCloudEntity;

    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, players, client) = mixed_block_session(&folder).await;
    for (index, target) in players.iter().enumerate() {
        let shooter = players[1 - index].get_entity();
        let center = hit().hit_pos();
        shooter.set_pos(center.add_raw(-5.0, 0.0, 0.0));
        target.get_entity().set_pos(center);
        let impact = center.add_raw(0.3, 1.5, 0.0);
        let projectile = Entity::new(world.clone(), impact, &EntityType::LINGERING_POTION);
        let lingering = LingeringPotionEntity::new_shot(projectile, shooter);
        let mut speed = stack(&Item::LINGERING_POTION, &Potion::SWIFTNESS);
        if index == 1 {
            speed.set_data_component(PotionDurationScaleImpl { scale: 0.5 });
        }
        lingering.set_item_stack(speed);
        lingering.on_hit(ProjectileHit::Entity {
            entity: target.clone(),
            hit_pos: impact,
            normal: Vector3::default(),
        });
        let actor = world
            .entities
            .load()
            .iter()
            .find(|actor| {
                let entity = actor.get_entity();
                entity.entity_type == &EntityType::AREA_EFFECT_CLOUD && !entity.is_removed()
            })
            .cloned()
            .ok_or("missing lingering potion")?;
        let cloud = actor
            .cast_any()
            .downcast_ref::<AreaEffectCloudEntity>()
            .ok_or("wrong cloud type")?;
        assert_eq!(cloud.get_entity().pos.load(), center);
        assert_eq!(cloud.owner.uuid(), Some(shooter.entity_uuid));
        let advance = |ticks| {
            for _ in 0..ticks {
                actor.tick(actor.as_ref(), &server);
            }
        };
        let living = &target.living_entity;
        let speed = || living.get_effect(&StatusEffect::SPEED).map(|e| e.duration);
        let expected = [900, 1800][index];
        advance(9);
        assert_eq!(speed(), None);
        advance(1);
        assert_eq!(speed(), Some(expected));
        let mut old = living.get_effect(&StatusEffect::SPEED).ok_or("no speed")?;
        old.duration = 40;
        living.add_effect(old);
        advance(19);
        assert_eq!(speed(), Some(40));
        advance(1);
        assert_eq!(speed(), Some(expected));
        assert_eq!(
            *cloud
                .duration
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            600
        );
        assert!(living.remove_effect(&StatusEffect::SPEED));
        world.remove_entity(actor.as_ref());
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_and_filtered_cloud_pulses_only_charge_accepted_targets() -> Check {
    use crate::{
        entity::area_effect_cloud::AreaEffectCloudEntity,
        plugin::{
            BoxFuture, EventHandler, EventPriority,
            api::events::entity::area_effect_cloud_apply::AreaEffectCloudApplyEvent,
        },
    };
    use std::sync::Mutex;

    struct Gate {
        keep: i32,
        seen: Mutex<Vec<Vec<i32>>>,
    }

    impl EventHandler<AreaEffectCloudApplyEvent> for Gate {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut AreaEffectCloudApplyEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let mut seen = self
                    .seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut ids = event.affected_entities.clone();
                ids.sort_unstable();
                seen.push(ids);
                match seen.len() {
                    1 => event.cancelled = true,
                    2 => event.affected_entities = vec![self.keep, self.keep, i32::MIN],
                    _ => {}
                }
            })
        }
    }

    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [bedrock, java], client) = mixed_block_session(&folder).await;
    let center = hit().hit_pos();
    bedrock.get_entity().set_pos(center);
    java.get_entity().set_pos(center);
    let gate = Arc::new(Gate {
        keep: bedrock.entity_id(),
        seen: Mutex::default(),
    });
    server.plugin_manager.register::<AreaEffectCloudApplyEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let actor = AreaEffectCloudEntity::lingering(
        Entity::new(world.clone(), center, &EntityType::AREA_EFFECT_CLOUD),
        stack(&Item::LINGERING_POTION, &Potion::SWIFTNESS),
        vec![(&StatusEffect::SPEED, 3600, 0, false, true, true)],
        None,
    );
    assert!(world.spawn_entity(actor.clone()));
    let step = |ticks| {
        for _ in 0..ticks {
            actor.tick(actor.as_ref(), &server);
        }
        [
            bedrock.living_entity.has_effect(&StatusEffect::SPEED),
            java.living_entity.has_effect(&StatusEffect::SPEED),
        ]
    };
    assert_eq!(step(10), [false, false]);
    assert_eq!(step(5), [true, false]);
    assert_eq!(step(5), [true, true]);
    assert_eq!(step(5), [true, true]);
    let mut both = vec![bedrock.entity_id(), java.entity_id()];
    both.sort_unstable();
    assert_eq!(
        *gate
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        [both.clone(), both, vec![java.entity_id()]]
    );
    let cloud = actor
        .cast_any()
        .downcast_ref::<AreaEffectCloudEntity>()
        .ok_or("cloud")?;
    let radius = *cloud
        .radius
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!((radius - 1.92).abs() < 0.0001);
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
