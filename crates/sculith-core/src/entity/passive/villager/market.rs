use super::{ReputationEventType, VillagerData, VillagerEntity, VillagerProfession, VillagerType};
use crate::{
    data::advancement_data::AdvancementManager,
    entity::{
        Entity, EntityBase,
        ai::brain::{
            BrainTick,
            behavior::{Behavior, work::WorkAtPoi},
            memory::{GlobalPos, types},
        },
        mob::Mob,
        player::{Player, advancement::PlayerAdvancement},
        r#type::load_entity,
    },
    net::bedrock::mixed_content_session,
    world::World,
};
use sculith_data::{
    Advancement, Block, dimension::Dimension, entity::EntityType, item::Item, item_stack::ItemStack,
};
use sculith_inventory::{
    merchant::merchant_screen_handler::MerchantScreenHandler, screen_handler::ScreenHandler,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::java::{client::play::MerchantOffer, server::play::SlotActionType};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};

mod bedrock_drop;
mod cartographer;
mod recovery;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(10.5, 100.0, 10.5);
const JOB: BlockPos = BlockPos::new(10, 99, 10);

fn trader(world: &Arc<World>, level: i32, xp: i32, max_uses: i32) -> Arc<VillagerEntity> {
    let trader = VillagerEntity::new(Entity::new(world.clone(), POS, &EntityType::VILLAGER));
    trader.set_villager_data(VillagerData::new(
        VillagerType::Plains,
        VillagerProfession::Fletcher,
        level,
    ));
    trader.set_villager_data_finalized(true);
    trader.xp.store(xp, Relaxed);
    trader
        .offers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(arrow_offer(max_uses));
    assert!(world.spawn_entity(trader.clone()));
    trader
}

fn arrow_offer(max_uses: i32) -> MerchantOffer {
    MerchantOffer {
        base_cost_a: ItemStack::new(12, &Item::EMERALD).into(),
        cost_b: None,
        output: ItemStack::new(1, &Item::ARROW).into(),
        reward_exp: false,
        uses: 0,
        max_uses,
        xp: 10,
        special_price: 0,
        price_multiplier: 0.05,
        demand: 0,
    }
}

fn screen<T>(player: &Player, f: impl FnOnce(&mut MerchantScreenHandler) -> T) -> Result<T> {
    let h = player
        .current_screen_handler
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut h = h.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(f(h
        .as_any_mut()
        .downcast_mut::<MerchantScreenHandler>()
        .ok_or("missing trading screen")?))
}

fn buy(handler: &mut MerchantScreenHandler, player: &Player, price: u8) {
    handler
        .inventory
        .set_stack(0, ItemStack::new(price, &Item::EMERALD));
    handler.update_result_slot();
    assert_eq!(handler.inventory.get_stack(2).item, &Item::ARROW);
    if player.client.bedrock().is_some() {
        assert!(handler.complete_bedrock_trade(player));
    } else {
        handler.on_slot_click(2, 0, SlotActionType::Pickup, player);
    }
    assert!(handler.inventory.get_stack(0).is_empty());
}

// Skip only the random choice of work task. Exercise the ordinary work behavior,
// villager restock eligibility and offer refresh while the screen is still open.
fn work(world: &Arc<World>, trader: &VillagerEntity, time: i64) {
    trader.mob_entity.with_brain(trader, |brain| {
        brain.set(types::JOB_SITE, GlobalPos::new(&Dimension::OVERWORLD, JOB));
        let mut tick = BrainTick {
            state: brain,
            world,
            mob: trader,
            time,
        };
        let mut work = WorkAtPoi::new();
        assert!(work.can_still_use(&mut tick));
        work.start(&mut tick);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_last_stock_unlocks_before_save_and_refreshes_both_screens() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, client) = mixed_content_session(&dir, "villager_trading").await;
    world.set_block_state(
        &JOB,
        Block::FLETCHING_TABLE.default_state.id,
        BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
    let manager = Arc::new(AdvancementManager::new(dir.path(), true, false));
    for (index, player) in players.iter().enumerate() {
        let mut progress = PlayerAdvancement::new(manager.clone(), player.gameprofile.id);
        progress.set_player(player);
        *player
            .advancements
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = progress;
        let merchant = trader(&world, 1, 0, 1);
        merchant.on_reputation_event_from(
            ReputationEventType::ZombieVillagerCured,
            player.get_entity().entity_uuid,
        );
        assert!(merchant.mob_interact(player, &mut ItemStack::EMPTY.clone()));
        screen(player, |h| {
            assert_eq!(h.offers[0].special_price, -6);
            buy(h, player, 6);
            assert!(h.offers[0].is_out_of_stock());
            h.inventory.set_stack(0, ItemStack::new(6, &Item::EMERALD));
            h.update_result_slot();
            assert!(h.inventory.get_stack(2).is_empty());
        })?;
        // A chunk can unload between the transaction and the next villager AI step.
        let mut nbt = NbtCompound::new();
        merchant.write_nbt(&mut nbt);
        let loaded = load_entity(&EntityType::VILLAGER, POS, &nbt, &world);
        let restored = loaded
            .cast_any()
            .downcast_ref::<VillagerEntity>()
            .ok_or("merchant failed to restore")?;
        assert_eq!(restored.xp.load(Relaxed), 10);
        assert_eq!(
            restored
                .villager_data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .level
                .0,
            2
        );
        let offers = restored
            .offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(offers.len() > 1);
        assert_eq!(offers[0].uses, 1);
        assert_eq!(restored.get_player_reputation(player), 125);
        merchant.villager_mob_tick();
        player.check_inventory_advancements();
        assert!(player.has_advancement(Advancement::ADVENTURE_TRADE));
        assert!(!player.has_advancement(Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT));
        assert_eq!(merchant.get_player_reputation(player), 127);
        screen(player, |h| {
            assert_eq!(h.offers.len(), offers.len());
            assert_eq!(h.offers[0].uses, 1);
            for (live, saved) in h.offers.iter().zip(&offers) {
                assert!(live.output.0.are_equal(saved.output.0.as_ref()));
            }
        })?;
        work(&world, &merchant, 2000);
        screen(player, |h| {
            assert_eq!(h.offers[0].uses, 0);
            assert_eq!(h.offers[0].demand, 1);
            assert_eq!(h.inventory.get_stack(2).item, &Item::ARROW);
            buy(h, player, 6);
        })?;
        assert!(!merchant.should_restock(4400, 0));
        work(&world, &merchant, 4401);
        assert_eq!(merchant.restocks_today.load(Relaxed), 2);
        screen(player, |h| buy(h, player, 7))?;
        assert!(!merchant.should_restock(7000, 0));
        player.close_handled_screen();
        let other = &players[1 - index];
        assert!(merchant.mob_interact(other, &mut ItemStack::EMPTY.clone()));
        screen(other, |h| assert_eq!(h.offers[0].special_price, 0))?;
        other.close_handled_screen();
        world.remove_entity(merchant.as_ref());
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_multiple_trades_before_ai_keep_all_crossed_tiers() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    let merchant = trader(&world, 2, 69, 12);
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    screen(&player, |h| {
        for _ in 0..9 {
            buy(h, &player, 12);
        }
    })?;
    merchant.villager_mob_tick();
    assert_eq!(merchant.xp.load(Relaxed), 159);
    assert_eq!(
        merchant
            .villager_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .level
            .0,
        4
    );
    screen(&player, |h| {
        assert!(h.offers.len() >= 3);
        assert_eq!(h.offers[0].uses, 9);
    })?;
    player.close_handled_screen();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merchant_trade_height_is_captured_per_purchase_and_flushed_on_departure() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [first, second], client) = mixed_content_session(&dir, "all").await;
    let manager = Arc::new(AdvancementManager::new(dir.path(), true, false));
    let below = Vector3::new(10.5, 318.999, 10.5);
    let high = Vector3::new(10.5, 319.0, 10.5);
    let merchant = trader(&world, 5, 250, 12);
    merchant.get_entity().set_pos(high);
    for player in [&first, &second] {
        let mut progress = PlayerAdvancement::new(manager.clone(), player.gameprofile.id);
        progress.set_player(player);
        *player
            .advancements
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = progress;
        player.get_entity().set_pos(below);
    }

    // A high purchase followed by a low purchase, then another customer on the same tick.
    assert!(merchant.mob_interact(&first, &mut ItemStack::EMPTY.clone()));
    first.get_entity().set_pos(high);
    screen(&first, |h| buy(h, &first, 12))?;
    assert!(!first.has_advancement(Advancement::ADVENTURE_TRADE));
    first.get_entity().set_pos(below);
    screen(&first, |h| buy(h, &first, 12))?;
    first.close_handled_screen();
    assert!(merchant.mob_interact(&second, &mut ItemStack::EMPTY.clone()));
    screen(&second, |h| buy(h, &second, 12))?;
    second.get_entity().set_pos(high);
    merchant.villager_mob_tick();
    first.check_inventory_advancements();
    second.check_inventory_advancements();
    assert!(first.has_advancement(Advancement::ADVENTURE_TRADE));
    assert!(first.has_advancement(Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT));
    assert!(second.has_advancement(Advancement::ADVENTURE_TRADE));
    assert!(!second.has_advancement(Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT));

    // Reverse the order, then leave before the next player tick.
    second.get_entity().set_pos(below);
    screen(&second, |h| buy(h, &second, 12))?;
    second.get_entity().set_pos(high);
    screen(&second, |h| buy(h, &second, 12))?;
    second.get_entity().set_pos(below);
    second.prepare_world_departure();
    assert!(second.has_advancement(Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT));
    assert!(
        second
            .advancements
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .revoke(
                Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT,
                "trade_at_world_height"
            )
    );
    second.check_inventory_advancements();
    assert!(!second.has_advancement(Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT));

    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
