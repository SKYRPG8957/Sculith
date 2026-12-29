use super::*;
use crate::entity::ai::test_support::world;
use sculith_data::{
    Block,
    block_properties::{ChestLikeProperties, ChestType},
    item::Item,
};
use sculith_inventory::Inventory;
use sculith_nbt::compound::NbtCompound;
use sculith_world::chunk::ChunkData;

type Check = Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(8, 100, 8);

fn place(world: &Arc<World>) -> (Arc<JukeboxBlockEntity>, Arc<ChestBlockEntity>) {
    world.set_block_state(
        &POS,
        Block::JUKEBOX.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let jukebox = Arc::new(JukeboxBlockEntity::new(POS));
    jukebox.set_world(Arc::downgrade(world));
    world.add_block_entity(jukebox.clone());
    world.set_block_state(
        &POS.up(),
        Block::CHEST.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let chest = Arc::new(ChestBlockEntity::new(POS.up()));
    world.add_block_entity(chest.clone());
    assert!(JukeboxLikeProperties::from_state_id(world.get_block_state_id(&POS)).playlist_mode);
    (jukebox, chest)
}

fn fixture(folder: &tempfile::TempDir) -> Arc<World> {
    let world = world(folder);
    world
        .level
        .loaded_chunks
        .insert(POS.chunk_position(), ChunkData::empty_sync(0, 0));
    world
}

fn saved(entity: &dyn BlockEntity) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    entity.write_nbt(&mut nbt);
    nbt
}

fn finish(world: &Arc<World>, jukebox: &JukeboxBlockEntity) {
    let end = jukebox.song_length_ticks.load(Ordering::Relaxed);
    assert_ne!(end, 0);
    jukebox
        .ticks_since_song_started
        .store(end, Ordering::Relaxed);
    jukebox.tick(world);
}

#[test]
fn cursor_clamps_imported_values_and_includes_the_old_slot_last() {
    let mut items: Slots = std::array::from_fn(|_| ItemStack::EMPTY.clone());
    items[0] = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    items[1] = ItemStack::new(2, &Item::MUSIC_DISC_CAT);
    items[3] = ItemStack::new(1, &Item::MUSIC_DISC_FLURRY);
    assert_eq!(next_slot(&items, None), Some(0));
    assert_eq!(next_slot(&items, Some(i32::MIN)), Some(0));
    assert_eq!(next_slot(&items, Some(i32::MAX)), Some(3));
    assert_eq!(next_slot(&items, Some(0)), Some(3));
    assert_eq!(next_slot(&items, Some(3)), Some(0));
    items[0] = ItemStack::EMPTY.clone();
    assert_eq!(next_slot(&items, Some(3)), Some(3));
}

#[tokio::test]
async fn restart_preserves_the_timer_then_swaps_whole_stacks_in_a_full_chest() -> Check {
    let folder = tempfile::tempdir()?;
    let world = fixture(&folder);
    let (jukebox, chest) = place(&world);
    let mut first = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    first.set_custom_name("First".into());
    let second = ItemStack::new(1, &Item::MUSIC_DISC_FLURRY);
    let mut third = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    third.set_custom_name("Third".into());
    for i in 0..chest.size() {
        chest.set_stack(i, ItemStack::new(9, &Item::BRICK));
    }
    chest.set_stack(2, first.clone());
    chest.set_stack(26, second.clone());
    jukebox.tick(&world);
    assert!(unchanged(&jukebox.get_record(), &first));
    assert!(chest.get_stack(2).is_empty());
    assert!(JukeboxLikeProperties::from_state_id(world.get_block_state_id(&POS)).has_record);
    let mut hand = third.clone();
    assert!(!jukebox.try_insert_record(JukeboxSong::Cat, || hand.split(1)));
    assert!(unchanged(&hand, &third));
    chest.set_stack(2, third.clone());

    let end = JukeboxSong::Cat.length_in_ticks() + JukeboxBlockEntity::SONG_END_PADDING_TICKS;
    jukebox
        .ticks_since_song_started
        .store(end - 1, Ordering::Relaxed);
    let data = saved(jukebox.as_ref());
    assert_eq!(data.get_int("playlist_position"), Some(2));
    assert_eq!(
        data.get_long("ticks_since_song_started"),
        Some((end - 1) as i64)
    );
    let restored = Arc::new(JukeboxBlockEntity::from_nbt(&data, POS));
    let upper = Arc::new(ChestBlockEntity::from_nbt(&saved(chest.as_ref()), POS.up()));
    world.add_block_entity(restored.clone());
    world.add_block_entity(upper.clone());

    restored.tick(&world);
    assert!(restored.is_playing());
    assert!(restored.get_record().are_equal(&first));
    assert!(upper.get_stack(26).are_equal(&second));
    restored.tick(&world);
    assert!(restored.get_record().are_equal(&second));
    assert!(upper.get_stack(26).are_equal(&first));
    assert_eq!(
        saved(restored.as_ref()).get_int("playlist_position"),
        Some(26)
    );
    assert_eq!(
        saved(restored.as_ref()).get_long("ticks_since_song_started"),
        Some(0)
    );

    finish(&world, &restored);
    assert!(restored.get_record().are_equal(&third));
    assert!(upper.get_stack(2).are_equal(&second));
    assert!(upper.get_stack(26).are_equal(&first));
    for i in (0..upper.size()).filter(|i| ![2, 26].contains(i)) {
        assert!(
            upper
                .get_stack(i)
                .are_equal(&ItemStack::new(9, &Item::BRICK))
        );
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn empty_chest_repeats_but_removal_or_pairing_retains_a_stopped_record() -> Check {
    let folder = tempfile::tempdir()?;
    let world = fixture(&folder);
    let (jukebox, chest) = place(&world);
    jukebox.tick(&world);
    assert!(jukebox.is_empty() && !jukebox.is_playing());
    let first = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    chest.set_stack(8, first.clone());
    jukebox.tick(&world);
    finish(&world, &jukebox);
    assert!(jukebox.is_playing() && chest.is_empty());
    assert!(unchanged(&jukebox.get_record(), &first));
    assert_eq!(saved(jukebox.as_ref()).get_int("playlist_position"), None);

    world.set_block_state(
        &POS.up(),
        Block::AIR.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    assert!(jukebox.is_playing());
    finish(&world, &jukebox);
    jukebox.tick(&world);
    assert!(!jukebox.is_playing());
    let stopped = jukebox.chunk_data_nbt().ok_or("missing saved record")?;
    assert_eq!(stopped.get_long("ticks_since_song_started"), None);
    let restored = Arc::new(JukeboxBlockEntity::from_nbt(&stopped, POS));
    world.add_block_entity(restored.clone());
    restored.tick(&world);
    assert!(!restored.is_playing());
    assert!(restored.get_record().are_equal(&first));

    world.set_block_state(
        &POS.up(),
        Block::TRAPPED_CHEST.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let trapped = world
        .get_block_entity(&POS.up())
        .and_then(BlockEntity::get_inventory)
        .ok_or("missing trapped chest")?;
    let next = ItemStack::new(1, &Item::MUSIC_DISC_FLURRY);
    trapped.set_stack(4, next.clone());
    restored.tick(&world);
    assert!(unchanged(&restored.get_record(), &next));
    assert!(trapped.get_stack(4).are_equal(&first));
    let mut pair = ChestLikeProperties::default(&Block::TRAPPED_CHEST);
    pair.r#type = ChestType::Left;
    world.set_block_state(
        &POS.up(),
        pair.to_state_id(&Block::TRAPPED_CHEST),
        BlockFlags::NOTIFY_ALL,
    );
    finish(&world, &restored);
    assert!(!restored.is_playing());
    assert!(unchanged(&restored.get_record(), &next));
    assert!(trapped.get_stack(4).are_equal(&first));
    assert_eq!(
        saved(restored.as_ref()).get_int("playlist_position"),
        Some(4)
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn busy_hopper_changed_priority_and_replaced_actor_cannot_consume_a_snapshot() -> Check {
    let folder = tempfile::tempdir()?;
    let world = fixture(&folder);
    let (jukebox, chest) = place(&world);
    let candidate = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    chest.set_stack(5, candidate.clone());
    let plan = Advance::plan(&world, &jukebox).ok_or("no candidate")?;
    let while_busy = {
        let _busy = world.hopper_moves.try_lock().map_err(|_| "busy hopper")?;
        plan.commit(&world, &jukebox)
    };
    assert!(while_busy.is_none());
    chest.set_stack(1, ItemStack::new(1, &Item::MUSIC_DISC_FLURRY));
    assert!(plan.commit(&world, &jukebox).is_none());
    let earlier = chest.remove_stack(1);
    assert_eq!(earlier.item.id, Item::MUSIC_DISC_FLURRY.id);
    let replacement = Arc::new(ChestBlockEntity::new(POS.up()));
    world.add_block_entity(replacement.clone());
    assert!(plan.commit(&world, &jukebox).is_none());
    assert!(replacement.is_empty() && jukebox.is_empty());
    assert!(unchanged(&chest.get_stack(5), &candidate));
    assert_eq!(saved(jukebox.as_ref()).get_int("playlist_position"), None);
    world.level.shutdown().await;
    Ok(())
}

struct VetoReturn {
    calls: std::sync::atomic::AtomicUsize,
    world: std::sync::Weak<World>,
}

impl crate::plugin::EventHandler<InventoryMoveItemEvent> for VetoReturn {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<crate::server::Server>,
        event: &'a mut InventoryMoveItemEvent,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(world) = self.world.upgrade() else {
                return;
            };
            if world.hopper_moves.try_lock().is_err() || event.item_amount != 1 {
                return;
            }
            if event.source_pos == POS.up()
                && event.target_pos == POS
                && event.item_id == Item::MUSIC_DISC_FLURRY.registry_key
            {
                self.calls.fetch_add(1, Ordering::Relaxed);
            } else if event.source_pos == POS
                && event.target_pos == POS.up()
                && event.item_id == Item::MUSIC_DISC_CAT.registry_key
            {
                self.calls.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn veto_of_return_leg_keeps_both_slots_and_restarts_the_old_timer() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) =
        crate::net::bedrock::mixed_content_session(&root, "all").await;
    let (jukebox, chest) = place(&world);
    let previous = ItemStack::new(1, &Item::MUSIC_DISC_CAT);
    jukebox.set_stack(0, previous.clone());
    let candidate = ItemStack::new(1, &Item::MUSIC_DISC_FLURRY);
    chest.set_stack(7, candidate.clone());
    let handler = Arc::new(VetoReturn {
        calls: std::sync::atomic::AtomicUsize::new(0),
        world: Arc::downgrade(&world),
    });
    server.plugin_manager.register::<InventoryMoveItemEvent, _>(
        handler.clone(),
        crate::plugin::api::events::EventPriority::Normal,
        true,
    );
    finish(&world, &jukebox);
    assert_eq!(handler.calls.load(Ordering::Relaxed), 2);
    assert!(unchanged(&jukebox.get_record(), &previous));
    assert!(unchanged(&chest.get_stack(7), &candidate));
    assert!(jukebox.is_playing());
    assert_eq!(
        saved(jukebox.as_ref()).get_int("playlist_position"),
        Some(7)
    );
    world.players.store(Arc::default());
    players[1]
        .client
        .java()
        .ok_or("missing Java client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
