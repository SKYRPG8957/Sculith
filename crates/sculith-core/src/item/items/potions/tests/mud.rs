use super::{
    Arc, BlockPos, Change, EntityBase, GROUP, GameMode, Hand, Item, ItemStack,
    MultiVersionJavaPacket, NetworkItemDescriptor, Packet, PacketWrite, Player, RawPacket,
    Relaxed, Result, SInventoryTransaction, Server, StatisticCategory, Throws, Vector3, attempt,
    session, stack, verify_projectile,
};
use crate::item::items::glass_bottle::water_bottle;
use sculith_data::{Block, BlockState};
use sculith_protocol::{codec::var_uint::VarUInt, java::server::play::SUseItemOn};
use sculith_world::world::BlockFlags;

const POS: BlockPos = BlockPos::new(10, 100, 11);

fn click_block(server: &Arc<Server>, player: &Arc<Player>, hand: Hand, face: u8) -> Result<()> {
    let y = f32::from(face);
    if let Some(client) = player.client.bedrock() {
        let mut payload = vec![0, 0, 2, 0, 0, 1];
        POS.write(&mut payload)?;
        payload.extend([face, 0, 0]);
        NetworkItemDescriptor::for_protocol(
            &player.inventory.held_item(),
            client.protocol_version.load(Relaxed) == 2225,
        )
        .write(&mut payload)?;
        player.bedrock_pos().to_f32_lossy().write(&mut payload)?;
        Vector3::new(0.5, y, 0.5).write(&mut payload)?;
        let state = player.world().get_block_state_id(&POS);
        VarUInt(BlockState::to_be_network_id(state)).write(&mut payload)?;
        payload.extend([0, 0]);
        let packet = RawPacket {
            id: SInventoryTransaction::PACKET_ID,
            payload: payload.into(),
        };
        client.handle_play_packet(player, server, &packet)?;
    } else {
        let client = player.client.java().ok_or("missing Java client")?;
        let mut payload = vec![u8::from(hand == Hand::Left)];
        payload.extend(POS.as_long().to_be_bytes());
        payload.push(face);
        for value in [0.5, y, 0.5] {
            payload.extend(value.to_be_bytes());
        }
        payload.extend([0, 0, 1]);
        let packet = RawPacket {
            id: SUseItemOn::to_id(client.version.load()),
            payload: payload.into(),
        };
        client
            .handle_play_packet(player, server, &packet)
            .map_err(|_| "Java block click failed")?;
    }
    Ok(())
}

fn water_on_dirt(
    server: &Arc<Server>,
    player: &Arc<Player>,
    hand: Hand,
    item: &'static Item,
) -> Result<()> {
    let world = player.world();
    let uses = || player.get_stat(StatisticCategory::Used, i32::from(item.id));
    for mode in [GameMode::Survival, GameMode::Creative] {
        player.gamemode.store(mode);
        let before = uses();
        let water = water_bottle().transmute_copy(item, 1);
        player.inventory.set_stack_in_hand(hand, water.clone());

        // Stone and the underside of dirt must pass without spending the bottle.
        for (block, face) in [(&Block::STONE, 1), (&Block::DIRT, 0)] {
            world.set_block_state(&POS, block.default_state.id, BlockFlags::FORCE_STATE);
            click_block(server, player, hand, face)?;
            assert_eq!(world.get_block_state_id(&POS), block.default_state.id);
            let held = player.inventory.get_stack_in_hand(hand);
            assert_eq!(held.uid, water.uid);
            assert!(held.are_equal(&water));
            assert_eq!(uses(), before);
        }

        click_block(server, player, hand, 1)?;
        assert_eq!(world.get_block_state_id(&POS), Block::MUD.default_state.id);
        let held = player.inventory.get_stack_in_hand(hand);
        if mode == GameMode::Creative {
            assert!(held.are_equal(&water));
            assert_eq!(held.uid, water.uid);
        } else {
            assert!(held.are_equal(&ItemStack::new(1, &Item::GLASS_BOTTLE)));
        }
        assert_eq!(uses(), before + 1);
    }
    Ok(())
}

fn non_water_fallback(
    server: &Arc<Server>,
    player: &Arc<Player>,
    item: &'static Item,
    hook: &Throws,
) -> Result<()> {
    let world = player.world();
    world.set_block_state(&POS, Block::DIRT.default_state.id, BlockFlags::FORCE_STATE);
    player.gamemode.store(GameMode::Survival);
    player.get_entity().set_rotation(0.0, 0.0);
    let potion = stack(item, 1);
    player.inventory.set_held_item(potion.clone());
    let uses = || player.get_stat(StatisticCategory::Used, i32::from(item.id));
    let before = uses();
    let attempts = hook.count.load(Relaxed);
    click_block(server, player, Hand::Right, 1)?;
    assert_eq!(world.get_block_state_id(&POS), Block::DIRT.default_state.id);
    assert_eq!(player.inventory.held_item().uid, potion.uid);
    assert_eq!(hook.count.load(Relaxed), attempts);
    assert_eq!(uses(), before);
    assert!(!player.is_on_cooldown(GROUP));

    let id = attempt(server, player, Hand::Right, hook, Change::Allow)?;
    verify_projectile(player, id, &potion)?;
    assert!(player.inventory.held_item().is_empty());
    assert_eq!(uses(), before + 1);
    player.set_item_cooldown(GROUP, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mud_counts_one_water_bottle_use_and_other_clicks_pass_on_both_editions() -> Result<()> {
    session(|server, [java, bedrock], hook| {
        for (player, hand) in [
            (java, Hand::Right),
            (java, Hand::Left),
            (bedrock, Hand::Right),
        ] {
            for item in [&Item::POTION, &Item::SPLASH_POTION, &Item::LINGERING_POTION] {
                water_on_dirt(server, player, hand, item)?;
            }
        }
        assert_eq!(hook.count.load(Relaxed), 0);
        for player in [java, bedrock] {
            for item in [&Item::SPLASH_POTION, &Item::LINGERING_POTION] {
                non_water_fallback(server, player, item, hook)?;
            }
        }
        Ok(())
    })
    .await
}
