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
