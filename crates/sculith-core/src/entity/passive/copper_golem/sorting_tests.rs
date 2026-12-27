use super::*;
use crate::{
    block::entities::{
        BlockEntity, chest::ChestBlockEntity, trapped_chest::TrappedChestBlockEntity,
    },
    entity::ai::goal::goal_selector::GoalSelector,
    net::bedrock::mixed_content_session,
    plugin::{
        EventHandler,
        api::events::{EventPriority, inventory::InventoryMoveItemEvent},
    },
    server::Server,
    world::World,
};
use futures::future::BoxFuture;
use sculith_data::{
    Block,
    block_properties::{ChestLikeProperties, ChestType, HorizontalFacing},
};
use sculith_inventory::Inventory;
use sculith_util::{math::vector3::Vector3, text::TextComponent};
use sculith_world::world::BlockFlags;
use std::sync::atomic::AtomicUsize;

type Check = Result<(), Box<dyn std::error::Error>>;
const WEST: BlockPos = BlockPos::new(9, 100, 10);
const EAST: BlockPos = BlockPos::new(11, 100, 10);
const NORTH: BlockPos = BlockPos::new(10, 100, 9);

async fn run(test: impl FnOnce(&Arc<Server>, &Arc<World>) -> Check) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    for x in 7..=14 {
        for z in 8..=12 {
            world.set_block_state(
                &BlockPos::new(x, 99, z),
                Block::STONE.default_state.id,
                BlockFlags::FORCE_STATE,
            );
        }
    }
    let result = test(&server, &world);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn spawn(world: &Arc<World>, saved: Option<&NbtCompound>) -> Arc<CopperGolemEntity> {
    let golem = CopperGolemEntity::new(Entity::new(
        world.clone(),
        Vector3::new(10.4, 100.0, 10.5),
        &EntityType::COPPER_GOLEM,
    ));
    if let Some(saved) = saved {
        EntityBase::read_nbt_non_mut(golem.as_ref(), saved);
    }
    assert!(world.spawn_entity(golem.clone()));
    golem
}

fn chest(
    world: &Arc<World>,
    pos: BlockPos,
    block: &Block,
    kind: ChestType,
    locked: bool,
) -> Arc<ChestBlockEntity> {
    let mut properties = ChestLikeProperties::default(block);
    properties.facing = HorizontalFacing::North;
    properties.r#type = kind;
    world.set_block_state(
        &pos,
        properties.to_state_id(block),
        BlockFlags::FORCE_STATE
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
    let mut data = NbtCompound::new();
    if locked {
        data.put_string("Lock", "staff".to_owned());
    }
    let actor = Arc::new(ChestBlockEntity::from_nbt(&data, pos));
    world.add_block_entity(actor.clone());
    actor
}

fn hand(golem: &CopperGolemEntity) -> ItemStack {
    golem.mob_entity.living_entity.held_item_from_equipment()
}

fn tick(golem: &CopperGolemEntity) {
    golem.get_entity().age.fetch_add(1, Ordering::Relaxed);
    golem
        .get_entity()
        .tick_count
        .fetch_add(1, Ordering::Relaxed);
    GoalSelector::tick(&golem.mob_entity.goals_selector, golem);
}

fn until(golem: &CopperGolemEntity, limit: usize, done: impl Fn() -> bool) {
    for _ in 0..limit {
        if done() {
            return;
        }
        tick(golem);
    }
    assert!(
        done(),
        "state {:?}, hand {}x{}",
        golem.get_state(),
        hand(golem).item_count,
        hand(golem).item.registry_key
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_sort_transfers_sixteen_after_sixty_ticks_and_resumes_after_reload() -> Check {
    run(|_, world| {
        let source = chest(
            world,
            WEST,
            &Block::WAXED_WEATHERED_COPPER_CHEST,
            ChestType::Single,
            false,
        );
        let target = chest(world, EAST, &Block::CHEST, ChestType::Single, false);
        let mut cargo = ItemStack::new(21, &Item::EMERALD);
        cargo.set_lore(vec![TextComponent::text("cargo")]);
        source.set_stack(3, cargo.clone());
        let golem = spawn(world, None);
        until(&golem, 125, || {
            golem.get_state() == CopperGolemState::GettingItem
        });
        assert_eq!(source.get_viewer_count(), 1);
        for _ in 0..58 {
            tick(&golem);
        }
        assert!(hand(&golem).is_empty());
        assert!(source.get_stack(3).are_equal(&cargo));
        tick(&golem);
        assert!(hand(&golem).are_equal(&cargo.copy_with_count(16)));
        assert!(source.get_stack(3).are_equal(&cargo.copy_with_count(5)));
        assert_eq!(source.get_viewer_count(), 0);
        let mut nbt = NbtCompound::new();
        EntityBase::write_nbt(golem.as_ref(), &mut nbt);
        world.remove_entity(golem.as_ref());
        let restored = spawn(world, Some(&nbt));
        assert!(hand(&restored).are_equal(&cargo.copy_with_count(16)));
        assert!(restored.mob_entity.drop_chance(&EquipmentSlot::MAIN_HAND) > 1.0);
        until(&restored, 160, || hand(&restored).is_empty());
        assert!(target.get_stack(0).are_equal(&cargo.copy_with_count(16)));
        assert!(source.get_stack(3).are_equal(&cargo.copy_with_count(5)));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_sort_retries_after_partial_full_and_unrelated_destinations() -> Check {
    run(|_, world| {
        let partial = chest(world, WEST, &Block::CHEST, ChestType::Single, false);
        partial.set_stack(0, ItemStack::new(62, &Item::STONE));
        for slot in 1..partial.size() {
            partial.set_stack(slot, ItemStack::new(64, &Item::COAL));
        }
        let unrelated = chest(world, NORTH, &Block::CHEST, ChestType::Single, false);
        unrelated.set_stack(0, ItemStack::new(1, &Item::COAL));
        world.set_block_state(
            &EAST,
            Block::TRAPPED_CHEST.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let target = Arc::new(TrappedChestBlockEntity::new(EAST));
        world.add_block_entity(target.clone());
        let golem = spawn(world, None);
        golem.mob_entity.set_item_slot_and_drop_when_killed(
            &EquipmentSlot::MAIN_HAND,
            ItemStack::new(16, &Item::STONE),
        );
        until(&golem, 145, || hand(&golem).item_count == 14);
        assert_eq!(partial.get_stack(0).item_count, 64);
        until(&golem, 260, || hand(&golem).is_empty());
        assert!(
            target
                .get_stack(0)
                .are_equal(&ItemStack::new(14, &Item::STONE))
        );
        assert!(unrelated.get_stack(1).is_empty());
        assert_eq!(target.get_viewer_count(), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_sort_respects_locks_blockage_and_double_chest_components() -> Check {
    run(|_, world| {
        let locked = chest(world, WEST, &Block::CHEST, ChestType::Single, true);
        assert!(locked.get_lock().is_some());
        let blocked = chest(world, EAST, &Block::CHEST, ChestType::Single, false);
        world.set_block_state(
            &EAST.up(),
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let left = chest(world, NORTH, &Block::CHEST, ChestType::Left, false);
        let right = chest(
            world,
            BlockPos::new(11, 100, 9),
            &Block::CHEST,
            ChestType::Right,
            false,
        );
        let mut named = ItemStack::new(24, &Item::STONE);
        named.set_lore(vec![TextComponent::text("distinct")]);
        right.set_stack(0, named.clone());
        let golem = spawn(world, None);
        golem.mob_entity.set_item_slot_and_drop_when_killed(
            &EquipmentSlot::MAIN_HAND,
            ItemStack::new(4, &Item::STONE),
        );
        until(&golem, 190, || hand(&golem).is_empty());
        assert!(locked.get_stack(0).is_empty() && blocked.get_stack(0).is_empty());
        assert!(right.get_stack(0).are_equal(&named));
        assert!(
            right
                .get_stack(1)
                .are_equal(&ItemStack::new(4, &Item::STONE))
        );
        assert!(left.get_stack(0).is_empty());
        Ok(())
    })
    .await
}

struct VetoOrReplace {
    calls: AtomicUsize,
    world: Weak<World>,
}

impl EventHandler<InventoryMoveItemEvent> for VetoOrReplace {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut InventoryMoveItemEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(world) = self.world.upgrade() else {
                return;
            };
            if event.source_pos != WEST || event.item_amount != 7 {
                return;
            }
            let Some(actor) = world.get_block_entity(&WEST) else {
                return;
            };
            let Some(chest) = actor.as_any().downcast_ref::<ChestBlockEntity>() else {
                return;
            };
            if world.hopper_moves.try_lock().is_err() || chest.items.try_write().is_err() {
                return;
            }
            match self.calls.fetch_add(1, Ordering::Relaxed) {
                0 => event.cancelled = true,
                1 => world.add_block_entity(Arc::new(ChestBlockEntity::new(WEST))),
                _ => {}
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_sort_cancel_and_actor_replacement_leave_the_original_untouched() -> Check {
    run(|server, world| {
        let source = chest(world, WEST, &Block::COPPER_CHEST, ChestType::Single, false);
        source.set_stack(0, ItemStack::new(7, &Item::GOLD_INGOT));
        let observer = Arc::new(VetoOrReplace {
            calls: AtomicUsize::new(0),
            world: Arc::downgrade(world),
        });
        server.plugin_manager.register::<InventoryMoveItemEvent, _>(
            observer.clone(),
            EventPriority::Normal,
            true,
        );
        let golem = spawn(world, None);
        until(&golem, 520, || observer.calls.load(Ordering::Relaxed) == 2);
        assert!(hand(&golem).is_empty());
        assert_eq!(source.get_stack(0).item_count, 7);
        assert_eq!(source.get_viewer_count(), 0);
        assert!(
            world
                .get_block_entity(&WEST)
                .and_then(BlockEntity::get_inventory)
                .ok_or("replacement")?
                .get_stack(0)
                .is_empty()
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_sort_never_steals_from_a_viewer_and_closes_on_removal() -> Check {
    run(|_, world| {
        let source = chest(
            world,
            WEST,
            &Block::EXPOSED_COPPER_CHEST,
            ChestType::Single,
            false,
        );
        source.set_stack(0, ItemStack::new(8, &Item::BRICK));
        source.on_open();
        let golem = spawn(world, None);
        for _ in 0..150 {
            tick(&golem);
        }
        assert_eq!(source.get_viewer_count(), 1);
        assert!(hand(&golem).is_empty());
        source.on_close();
        until(&golem, 190, || {
            golem.get_state() == CopperGolemState::GettingItem
        });
        assert_eq!(source.get_viewer_count(), 1);
        world.remove_entity(golem.as_ref());
        assert_eq!(source.get_viewer_count(), 0);
        assert_eq!(source.get_stack(0).item_count, 8);
        Ok(())
    })
    .await
}
