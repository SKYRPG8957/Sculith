use super::{fire_charge::FireChargeItem, flint_and_steel::FlintAndSteelItem};
use crate::{
    entity::{EntityBase, player::Player},
    item::ItemBehaviour,
    plugin::{
        EventHandler,
        api::events::{
            EventPriority, block::block_ignite::BlockIgniteEvent,
            world::portal_create::PortalCreateEvent,
        },
    },
    server::Server,
    world::{BUILD_MARKER_BYPASS, World},
};
use futures::future::BoxFuture;
use sculith_data::{Block, BlockDirection, item::Item, item_stack::ItemStack};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
};
use sculith_world::world::BlockFlags;
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    Ignite(BlockPos),
    Portal(BlockPos),
}

#[derive(Default)]
struct Hooks {
    seen: Mutex<Vec<Notice>>,
    veto: Mutex<Option<Notice>>,
    remove: Mutex<Option<BlockPos>>,
    world: Weak<World>,
    edit_on_create: Mutex<Option<(BlockPos, &'static Block)>>,
}

impl Hooks {
    fn register(server: &Arc<Server>, world: &World, player: &Player) -> Arc<Self> {
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
        player.gamemode.store(GameMode::Survival);
        player.get_entity().set_pos(Vector3::new(14.5, 100.0, 10.5));
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(1, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(1, 0));
        let hooks = Arc::new(Self {
            world: Arc::downgrade(&player.world()),
            ..Self::default()
        });
        server.plugin_manager.register::<BlockIgniteEvent, _>(
            hooks.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<PortalCreateEvent, _>(
            hooks.clone(),
            EventPriority::Normal,
            true,
        );
        hooks
    }

    fn record(&self, notice: Notice) -> bool {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(notice);
        *self
            .veto
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Some(notice)
    }

    fn take(&self) -> Vec<Notice> {
        std::mem::take(
            &mut *self
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn veto(&self, event: Option<Notice>) {
        *self
            .veto
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = event;
    }
}

impl EventHandler<BlockIgniteEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockIgniteEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.record(Notice::Ignite(event.block_pos)) {
                event.cancelled = true;
            }
            let removed = self
                .remove
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let (Some(pos), Some(player)) = (removed, &event.player) {
                set(&player.world(), pos, &Block::AIR);
            }
        })
    }
}

impl EventHandler<PortalCreateEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PortalCreateEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.record(Notice::Portal(event.block_pos)) {
                event.cancelled = true;
            }
            let change = self
                .edit_on_create
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let (Some((pos, block)), Some(world)) = (change, self.world.upgrade()) {
                set(&world, pos, block);
            }
        })
    }
}

fn set(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(
        &pos,
        block.default_state.id,
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn light(
    server: &Server,
    player: &Player,
    item: &mut ItemStack,
    support: BlockPos,
    face: BlockDirection,
) -> bool {
    let behaviour: &dyn ItemBehaviour = if item.item == &Item::FIRE_CHARGE {
        &FireChargeItem
    } else {
        &FlintAndSteelItem
    };
    behaviour
        .use_on_block(
            item,
            player,
            support,
            face,
            Vector3::new(0.5, 1.0, 0.5),
            player.world().get_block(&support),
            server,
        )
        .consumes_action()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignition_veto_targets_the_changed_cell_and_never_charges_for_denial() -> std::io::Result<()>
{
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    let hooks = Hooks::register(&server, &world, &bedrock);
    let support = BlockPos::new(15, 100, 8);
    let fire = BlockPos::new(16, 100, 8);
    set(&world, support, &Block::STONE);
    set(&world, support.down().down(), &Block::DENY);
    set(&world, fire.down(), &Block::NETHERRACK);
    set(&world, fire.down().down(), &Block::ALLOW);
    let click =
        |stack: &mut ItemStack| light(&server, &bedrock, stack, support, BlockDirection::East);
    let mut charge = ItemStack::new(2, &Item::FIRE_CHARGE);
    let mut steel = ItemStack::new(1, &Item::FLINT_AND_STEEL);

    hooks.veto(Some(Notice::Ignite(fire)));
    assert!(!click(&mut charge));
    assert_eq!(hooks.take(), [Notice::Ignite(fire)]);
    assert!(world.get_block_state(&fire).is_air());
    assert_eq!(charge.item_count, 2);

    // No portal frame exists. A portal-only veto must not block ordinary fire.
    hooks.veto(Some(Notice::Portal(fire)));
    assert!(click(&mut steel));
    assert_eq!(hooks.take(), [Notice::Ignite(fire)]);
    assert_eq!(world.get_block(&fire), &Block::FIRE);
    assert_eq!(steel.get_damage(), 1);
    set(&world, fire, &Block::AIR);
    set(&world, fire.down().down(), &Block::DENY);
    assert!(!click(&mut steel));
    assert_eq!(steel.get_damage(), 1);
    assert!(world.get_block_state(&fire).is_air());

    set(&world, fire.down().down(), &Block::ALLOW);
    assert!(click(&mut charge));
    assert_eq!(charge.item_count, 1);
    bedrock.gamemode.store(GameMode::Creative);
    for item in [&mut charge, &mut steel] {
        set(&world, fire, &Block::AIR);
        assert!(click(item));
        assert_eq!(world.get_block(&fire), &Block::FIRE);
    }
    assert_eq!(charge.item_count, 1);
    assert_eq!(steel.get_damage(), 1);
    world.players.store(Arc::default());
    if let Some(java_client) = java.client.java() {
        java_client.close();
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nether_ignition_checks_the_full_frame_across_the_chunk_edge() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    let hooks = Hooks::register(&server, &world, &java);
    let fire = BlockPos::new(15, 100, 8);
    let edge = BlockPos::new(16, 98, 8);
    let roof = BlockPos::new(16, 103, 8);
    for x in 14..=17 {
        for y in 99..=103 {
            if x == 14 || x == 17 || y == 99 || y == 103 {
                set(&world, BlockPos::new(x, y, 8), &Block::OBSIDIAN);
            }
        }
    }
    let interior = |block: &Block| {
        for x in 15..=16 {
            for y in 100..=102 {
                assert_eq!(world.get_block(&BlockPos::new(x, y, 8)), block);
            }
        }
    };
    let mut stack = ItemStack::new(2, &Item::FIRE_CHARGE);
    let click = |item: &mut ItemStack| light(&server, &java, item, fire.down(), BlockDirection::Up);
    set(&world, fire.down().down(), &Block::ALLOW);
    set(&world, edge, &Block::DENY);
    assert!(!click(&mut stack));
    assert_eq!(stack.item_count, 2);
    interior(&Block::AIR);
    drop(hooks.take());

    set(&world, edge, &Block::ALLOW);
    hooks.veto(Some(Notice::Ignite(fire)));
    assert!(!click(&mut stack));
    assert_eq!(hooks.take(), [Notice::Ignite(fire)]);
    interior(&Block::AIR);

    hooks.veto(Some(Notice::Portal(fire)));
    assert!(!click(&mut stack));
    assert_eq!(hooks.take(), [Notice::Ignite(fire), Notice::Portal(fire)]);
    interior(&Block::AIR);
    assert_eq!(stack.item_count, 2);

    // Losing the frame during the ignition hook must not fall back to plain fire.
    hooks.veto(None);
    *hooks
        .remove
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(roof);
    assert!(!click(&mut stack));
    assert_eq!(hooks.take(), [Notice::Ignite(fire)]);
    interior(&Block::AIR);
    assert_eq!(stack.item_count, 2);

    set(&world, roof, &Block::OBSIDIAN);
    for (pos, change, restore) in [
        (edge, &Block::DENY, &Block::ALLOW),
        (roof, &Block::AIR, &Block::OBSIDIAN),
    ] {
        *hooks
            .edit_on_create
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((pos, change));
        assert!(!click(&mut stack));
        assert_eq!(hooks.take(), [Notice::Ignite(fire), Notice::Portal(fire)]);
        assert_eq!(world.get_block(&pos), change);
        interior(&Block::AIR);
        assert_eq!(stack.item_count, 2);
        assert!(
            world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_type(&fire)
                .is_none()
        );
        set(&world, pos, restore);
    }
    assert!(click(&mut stack));
    assert_eq!(hooks.take(), [Notice::Ignite(fire), Notice::Portal(fire)]);
    interior(&Block::NETHER_PORTAL);
    assert_eq!(stack.item_count, 1);
    assert_eq!(
        world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_type(&fire),
        Some(sculith_data::poi_type::PoiType::NetherPortal)
    );
    world.players.store(Arc::default());
    if let Some(java_client) = java.client.java() {
        java_client.close();
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn largest_portal_requires_the_last_column_across_three_chunks() -> std::io::Result<()> {
    use sculith_data::block_properties::{HorizontalAxis, NetherPortalLikeProperties};
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    let hooks = Hooks::register(&server, &world, &bedrock);
    bedrock
        .get_entity()
        .set_pos(Vector3::new(10.5, 100.0, 14.5));
    for z in 1..=2 {
        world
            .level
            .loaded_chunks
            .entry(Vector2::new(0, z))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(0, z));
    }
    for z in 15..=35 {
        for y in [99, 121] {
            set(&world, BlockPos::new(8, y, z), &Block::OBSIDIAN);
        }
    }
    for y in 100..=120 {
        for z in [14, 36] {
            set(&world, BlockPos::new(8, y, z), &Block::OBSIDIAN);
        }
    }
    let edge = BlockPos::new(8, 98, 35);
    let support = BlockPos::new(8, 99, 15);
    let cells = || BlockPos::iterate(support.up(), BlockPos::new(8, 120, 35));
    let mut charge = ItemStack::new(2, &Item::FIRE_CHARGE);
    set(&world, edge, &Block::DENY);
    assert!(!light(
        &server,
        &bedrock,
        &mut charge,
        support,
        BlockDirection::Up
    ));
    assert_eq!(charge.item_count, 2);
    assert!(cells().all(|p| world.get_block_state(&p).is_air()));
    assert_eq!(hooks.take(), [Notice::Ignite(support.up())]);
    set(&world, edge, &Block::ALLOW);
    assert!(light(
        &server,
        &bedrock,
        &mut charge,
        support,
        BlockDirection::Up
    ));
    assert_eq!(charge.item_count, 1);
    assert_eq!(
        hooks.take(),
        [Notice::Ignite(support.up()), Notice::Portal(support.up())]
    );
    let mut portal = NetherPortalLikeProperties::default(&Block::NETHER_PORTAL);
    portal.axis = HorizontalAxis::Z;
    let expected = portal.to_state_id(&Block::NETHER_PORTAL);
    assert_eq!(
        cells()
            .filter(|p| world.get_block_state_id(p) == expected)
            .count(),
        441
    );

    world.players.store(Arc::default());
    if let Some(java_client) = java.client.java() {
        java_client.close();
    }
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
