use crate::{
    entity::{EntityBase, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            entity::entity_potion_effect::EntityPotionEffectEvent, raid::RaidTriggerEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{
    data_component_impl::OminousBottleAmplifierImpl, effect::StatusEffect, item::Item,
    item_stack::ItemStack, potion::Effect, statistic::CustomStatistic,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{Difficulty, Hand, math::position::BlockPos};
use std::sync::{
    Arc, PoisonError, Weak,
    atomic::{AtomicBool, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const HOME: BlockPos = BlockPos::new(9, 100, 10);

fn village(world: &World) {
    world
        .portal_poi
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add(HOME, "minecraft:home");
    assert!(world.is_village(&HOME));
}

fn drink(server: &Server, player: &Player, amplifier: u8) -> Result {
    let mut stack = ItemStack::new(1, &Item::OMINOUS_BOTTLE);
    if amplifier > 0 {
        stack.set_data_component(OminousBottleAmplifierImpl {
            amplifier: i32::from(amplifier),
        });
    }
    player.inventory.set_held_item(stack.clone());
    player.living_entity.set_active_hand(Hand::Right, stack, 32);
    for _ in 0..31 {
        player
            .living_entity
            .tick_with_deadline(player, server, None);
    }
    assert!(!player.has_effect(&StatusEffect::BAD_OMEN));
    player
        .living_entity
        .tick_with_deadline(player, server, None);
    let effect = player
        .get_effect(&StatusEffect::BAD_OMEN)
        .ok_or("no bottle effect")?;
    assert_eq!((effect.duration, effect.amplifier), (120_000, amplifier));
    assert!(player.inventory.held_item().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ominous_bottles_keep_raid_level_and_original_village_after_reload() -> Result {
    for (index, amplifier) in [(0, 0), (1, 4)] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, players, client) =
            mixed_content_session(&dir, if index == 0 { "raids" } else { "all" }).await;
        let player = players[index].as_ref();
        drink(&server, player, amplifier)?;
        player.tick_raid_omen();
        assert!(player.has_effect(&StatusEffect::BAD_OMEN));
        village(&world);
        let home = player.get_entity().block_pos.load();
        player.tick_raid_omen();
        let effect = player
            .get_effect(&StatusEffect::RAID_OMEN)
            .ok_or("missing raid countdown")?;
        assert_eq!((effect.duration, effect.amplifier), (600, amplifier));
        assert!(!player.has_effect(&StatusEffect::BAD_OMEN));
        player
            .get_entity()
            .set_pos(BlockPos::new(232, 100, -9).to_f64());
        let mut save = NbtCompound::new();
        player.write_nbt(&mut save);
        player.clear_raid_omen_position();
        player.read_nbt_non_mut(&save);
        assert_eq!(player.get_raid_omen_position(), Some(home));
        for _ in 0..599 {
            player
                .living_entity
                .tick_with_deadline(player, &server, None);
        }
        assert!(
            world
                .raids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .raid_map
                .is_empty()
        );
        player
            .living_entity
            .tick_with_deadline(player, &server, None);
        assert_eq!(player.get_raid_omen_position(), None);
        assert_eq!(player.get_custom_stat(CustomStatistic::RaidTrigger), 1);
        {
            let active = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
            let raid = active.get_raid_at(&home).ok_or("wrong village")?;
            assert_eq!(raid.center, home);
            assert_eq!(raid.get_raid_omen_level(), i32::from(amplifier) + 1);
            assert_eq!(raid.has_bonus_wave(), amplifier > 0);
        };
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

fn omen(player: &Player, amplifier: u8) {
    player.add_effect(Effect {
        effect_type: &StatusEffect::BAD_OMEN,
        duration: 120_000,
        amplifier,
        ambient: false,
        show_particles: false,
        show_icon: true,
        blend: false,
    });
    player.tick_raid_omen();
}

fn expire(server: &Server, player: &Player) -> Result {
    player
        .living_entity
        .active_effects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(&StatusEffect::RAID_OMEN)
        .ok_or("not counting down")?
        .duration = 1;
    player
        .living_entity
        .tick_with_deadline(player, server, None);
    player
        .living_entity
        .tick_with_deadline(player, server, None);
    assert!(!player.has_effect(&StatusEffect::RAID_OMEN));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_levels_stack_to_five_without_retriggering_after_the_first_wave() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [first, second], client) = mixed_content_session(&dir, "all").await;
    village(&world);
    omen(&first, 2);
    expire(&server, &first)?;
    {
        let mut raids = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
        let raid = raids.get_raid_at_mut(&HOME).ok_or("missing raid")?;
        assert_eq!(raid.get_raid_omen_level(), 3);
        raid.started = true;
        raid.groups_spawned = 1;
    };
    omen(&second, 3);
    expire(&server, &second)?;
    let level = world
        .raids
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_raid_at(&HOME)
        .ok_or("lost raid")?
        .get_raid_omen_level();
    assert_eq!(level, 5);
    assert_eq!(second.get_custom_stat(CustomStatistic::RaidTrigger), 0);
    omen(&first, 0);
    assert!(first.has_effect(&StatusEffect::BAD_OMEN));
    assert!(!first.has_effect(&StatusEffect::RAID_OMEN));
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

struct Veto {
    world: Weak<World>,
    potion: AtomicBool,
    triggered: AtomicBool,
}
impl EventHandler<EntityPotionEffectEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityPotionEffectEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.potion.load(Relaxed)
                && event.effect_name == StatusEffect::RAID_OMEN.translation_key
            {
                event.cancelled = true;
            }
        })
    }
}
impl EventHandler<RaidTriggerEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut RaidTriggerEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert!(
                self.world
                    .upgrade()
                    .is_some_and(|w| w.raids.try_lock().is_ok())
            );
            assert!(!self.triggered.swap(true, Relaxed));
            event.cancelled = true;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_omen_honors_peaceful_pack_and_both_approval_points() -> Result {
    for modules in ["all", "none", "entity.pillager"] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [player, _], client) = mixed_content_session(&dir, modules).await;
        village(&world);
        world.set_difficulty(Difficulty::Peaceful);
        omen(&player, 0);
        assert!(player.has_effect(&StatusEffect::BAD_OMEN));
        world.set_difficulty(Difficulty::Normal);
        let veto = Arc::new(Veto {
            world: Arc::downgrade(&world),
            potion: AtomicBool::new(true),
            triggered: AtomicBool::new(false),
        });
        server
            .plugin_manager
            .register::<EntityPotionEffectEvent, _>(veto.clone(), EventPriority::Normal, true);
        server.plugin_manager.register::<RaidTriggerEvent, _>(
            veto.clone(),
            EventPriority::Normal,
            true,
        );
        player.tick_raid_omen();
        assert!(player.has_effect(&StatusEffect::BAD_OMEN));
        assert!(player.get_raid_omen_position().is_none());
        veto.potion.store(false, Relaxed);
        player.tick_raid_omen();
        if modules == "all" {
            expire(&server, &player)?;
            assert!(veto.triggered.load(Relaxed));
        } else {
            assert!(player.has_effect(&StatusEffect::BAD_OMEN));
            assert!(!player.has_effect(&StatusEffect::RAID_OMEN));
        }
        assert!(player.get_raid_omen_position().is_none());
        assert_eq!(player.get_custom_stat(CustomStatistic::RaidTrigger), 0);
        assert!(
            world
                .raids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .raid_map
                .is_empty()
        );
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}
