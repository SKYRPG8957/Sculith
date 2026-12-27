use super::*;
use crate::block::blocks::redstone::dispenser::tests::fire_dispenser;
use crate::entity::r#type::from_type;
use crate::plugin::api::events::entity::entity_enter_love_mode::EntityEnterLoveModeEvent;
use crate::{
    entity::{
        ageable::AgeableMob,
        passive::axolotl::{AxolotlEntity, AxolotlVariant},
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            entity::{creature_spawn::CreatureSpawnEvent, entity_spawn::EntitySpawnEvent},
            player::player_bucket_entity::PlayerBucketEntityEvent,
        },
    },
    server::Server,
};
use sculith_data::block_properties::Facing;
use sculith_data::data_component_impl::AxolotlVariantImpl;
use sculith_util::text::TextComponent;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use uuid::Uuid;

type Check = Result<(), Box<dyn std::error::Error>>;
const DEST: BlockPos = BlockPos::new(9, 100, 10);
const SOURCE: Vector3<f64> = Vector3::new(11.0, 100.0, 10.5);

async fn run(
    modules: &str,
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check,
) -> Check {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, players, client) = mixed_content_session(&directory, modules).await;
    for player in &players {
        player.gamemode.store(GameMode::Survival);
        player.inventory.set_selected_slot(4);
        world.set_block_state(
            &BlockPos::floored_v(player.position()).down(),
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
    }
    let result = check(&server, &world, &players);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

// Follow the packet handlers, including their final write of the local stack.
fn collect(target: &dyn EntityBase, player: &Arc<Player>, hand: Hand) {
    let mut stack = player.inventory.get_stack_in_hand(hand);
    if target
        .interact_with_hand(player, &mut stack, hand)
        .is_none()
    {
        stack = player.inventory.held_item();
        target.interact(player, &mut stack);
        player.inventory.set_held_item(stack);
    } else {
        player.inventory.set_stack_in_hand(hand, stack);
    }
}

fn release(player: &Player, hand: Hand) {
    let stack = player.inventory.get_stack_in_hand(hand);
    FilledBucketItem.normal_use_with_hand(stack.item, player, 0.0, 90.0, hand);
}

fn live(world: &World, kind: &EntityType) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|mob| mob.get_entity().entity_type == kind && mob.get_entity().is_alive())
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axolotl_bucket_preserves_identity_data_in_either_hand() -> Check {
    run("mob_axolotl", |_, world, players| {
        for (player, hand) in players.iter().zip([Hand::Right, Hand::Left]) {
            let original = from_type(&EntityType::AXOLOTL, SOURCE, world, Uuid::new_v4());
            let axolotl = original
                .cast_any()
                .downcast_ref::<AxolotlEntity>()
                .ok_or("axolotl")?;
            axolotl.set_variant(AxolotlVariant::Blue);
            axolotl.set_age(-313);
            axolotl.set_age_locked(true);
            axolotl.mob_entity.living_entity.set_health(1.5);
            let name = TextComponent::text("Lagoon");
            original.get_entity().set_custom_name(name.clone());
            original.get_entity().set_silent(true);
            assert!(world.spawn_entity(original.clone()));
            player
                .inventory
                .set_held_item(ItemStack::new(3, &Item::EMERALD));
            player
                .inventory
                .set_stack_in_hand(hand, ItemStack::new(1, &Item::WATER_BUCKET));
            collect(original.as_ref(), player, hand);
            let filled = player.inventory.get_stack_in_hand(hand);
            assert_eq!(filled.item.id, Item::AXOLOTL_BUCKET.id);
            assert_eq!(filled.item_count, 1);
            assert!(!original.get_entity().is_alive());
            assert_eq!(
                filled
                    .get_data_component::<AxolotlVariantImpl>()
                    .ok_or("variant")?
                    .value,
                "blue"
            );
            let tag = filled
                .get_data_component::<BucketEntityDataImpl>()
                .and_then(|data| data.nbt.as_ref())
                .ok_or("data")?;
            assert_eq!(tag.get_int("Age"), Some(-313));
            assert_eq!(tag.get_bool("AgeLocked"), Some(true));
            assert!(tag.get("UUID").is_none() && tag.get("Pos").is_none());
            release(player, hand);
            assert_eq!(
                player.inventory.get_stack_in_hand(hand).item.id,
                Item::BUCKET.id
            );
            if hand == Hand::Left {
                assert!(
                    player
                        .inventory
                        .held_item()
                        .are_equal(&ItemStack::new(3, &Item::EMERALD))
                );
            }
            assert_eq!(
                world.get_block(&BlockPos::floored_v(player.position())).id,
                Block::WATER.id
            );
            let actors = live(world, &EntityType::AXOLOTL);
            assert_eq!(actors.len(), 1);
            let restored = actors[0]
                .cast_any()
                .downcast_ref::<AxolotlEntity>()
                .ok_or("restored axolotl")?;
            assert_eq!(restored.get_variant(), AxolotlVariant::Blue);
            assert!(restored.is_from_bucket() && restored.is_age_locked());
            assert_eq!(restored.get_age(), -313);
            assert_eq!(
                restored.mob_entity.living_entity.health.load().to_bits(),
                1.5f32.to_bits()
            );
            let entity = actors[0].get_entity();
            assert_eq!(*entity.custom_name.load_full(), Some(name));
            assert_ne!(entity.entity_uuid, original.get_entity().entity_uuid);
            assert!(entity.is_silent());
            entity.remove();
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fish_and_tadpole_survive_a_single_capture_and_dispenser_release() -> Check {
    run("all", |_, world, [player, second]| {
        for (kind, bucket) in [
            (&EntityType::COD, &Item::COD_BUCKET),
            (&EntityType::SALMON, &Item::SALMON_BUCKET),
            (&EntityType::PUFFERFISH, &Item::PUFFERFISH_BUCKET),
            (&EntityType::TROPICAL_FISH, &Item::TROPICAL_FISH_BUCKET),
            (&EntityType::TADPOLE, &Item::TADPOLE_BUCKET),
        ] {
            let original = from_type(kind, SOURCE, world, Uuid::new_v4());
            if kind == &EntityType::TADPOLE {
                let mut data = NbtCompound::new();
                data.put_int("Age", 1733);
                data.put_bool("AgeLocked", true);
                original
                    .get_mob()
                    .and_then(|m| m.as_bucketable())
                    .ok_or("tadpole")?
                    .load_from_bucket_tag(&data);
            }
            assert!(world.spawn_entity(original.clone()));
            for actor in [player, second] {
                actor
                    .inventory
                    .set_held_item(ItemStack::new(1, &Item::WATER_BUCKET));
                collect(original.as_ref(), actor, Hand::Right);
            }
            let filled = player.inventory.held_item();
            assert_eq!(filled.item.id, bucket.id);
            assert_eq!(second.inventory.held_item().item.id, Item::WATER_BUCKET.id);
            assert_eq!(
                fire_dispenser(world, DEST.down(), Facing::Up, filled)
                    .item
                    .id,
                Item::BUCKET.id
            );
            let actors = live(world, kind);
            assert_eq!(actors.len(), 1);
            let restored = actors[0]
                .get_mob()
                .and_then(|m| m.as_bucketable())
                .ok_or("restored")?;
            assert!(restored.is_from_bucket());
            if kind == &EntityType::TADPOLE {
                let mut result = ItemStack::new(1, bucket);
                restored.save_to_bucket_tag(&mut result);
                let tag = result
                    .get_data_component::<BucketEntityDataImpl>()
                    .and_then(|data| data.nbt.as_ref())
                    .ok_or("tadpole data")?;
                assert_eq!(tag.get_int("Age"), Some(1733));
                assert_eq!(tag.get_bool("AgeLocked"), Some(true));
            }
            actors[0].get_entity().remove();
        }
        Ok(())
    })
    .await
}

#[derive(Default)]
struct Gate {
    action: AtomicU8,
    creatures: AtomicU8,
    actors: AtomicU8,
}

impl Gate {
    fn install(server: &Server) -> Arc<Self> {
        let gate = Arc::new(Self::default());
        server
            .plugin_manager
            .register::<PlayerBucketEntityEvent, _>(gate.clone(), EventPriority::Normal, true);
        server.plugin_manager.register::<CreatureSpawnEvent, _>(
            gate.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            gate.clone(),
            EventPriority::Normal,
            true,
        );
        gate
    }
}

impl EventHandler<PlayerBucketEntityEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerBucketEntityEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.action.load(Relaxed) {
                1 => event.cancelled = true,
                2 => event
                    .player
                    .inventory
                    .set_stack_in_hand(Hand::Left, ItemStack::new(3, &Item::EMERALD)),
                3 => event.player.world().players.store(Arc::default()),
                _ => (),
            }
        })
    }
}

impl EventHandler<CreatureSpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CreatureSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.spawn_reason == "bucket" {
                self.creatures.fetch_add(1, Relaxed);
                match self.action.load(Relaxed) {
                    4 => event.cancelled = true,
                    5 => {
                        if let Some(actor) = &event.player {
                            actor
                                .inventory
                                .set_held_item(ItemStack::new(2, &Item::DIAMOND));
                        }
                    }
                    _ => (),
                }
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::COD.id.to_string() {
                self.actors.fetch_add(1, Relaxed);
                match self.action.load(Relaxed) {
                    6 => event.cancelled = true,
                    9 => {
                        event.world.set_block_state(
                            &BlockPos::new(9, 25, 10),
                            Block::DENY.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    7 => {
                        event.world.set_block_state(
                            &DEST,
                            Block::GLASS.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    _ => (),
                }
            }
            if event.entity_type == EntityType::ITEM.id.to_string()
                && self.action.load(Relaxed) == 8
            {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_hooks_cannot_erase_a_new_hand_or_capture_after_session_exit() -> Check {
    run("all", |server, world, [_, java]| {
        let fish = from_type(&EntityType::COD, SOURCE, world, Uuid::new_v4());
        assert!(world.spawn_entity(fish.clone()));
        let gate = Gate::install(server);
        for action in [1, 2, 3] {
            gate.action.store(action, Relaxed);
            let water = ItemStack::new(1, &Item::WATER_BUCKET);
            java.inventory.set_stack_in_hand(Hand::Left, water.clone());
            collect(fish.as_ref(), java, Hand::Left);
            let expected = if action == 2 {
                ItemStack::new(3, &Item::EMERALD)
            } else {
                water
            };
            assert!(
                java.inventory
                    .get_stack_in_hand(Hand::Left)
                    .are_equal(&expected)
            );
            assert!(fish.get_entity().is_alive());
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_spawn_hooks_precede_fluid_and_bucket_consumption() -> Check {
    run("mob_cod", |server, world, [player, _]| {
        let gate = Gate::install(server);
        for action in [4, 5, 6, 7] {
            gate.action.store(action, Relaxed);
            let bucket = ItemStack::new(1, &Item::COD_BUCKET);
            player.inventory.set_held_item(bucket.clone());
            release(player, Hand::Right);
            let expected = if action == 5 {
                ItemStack::new(2, &Item::DIAMOND)
            } else {
                bucket
            };
            assert!(player.inventory.held_item().are_equal(&expected));
            let block = if action == 7 {
                &Block::GLASS
            } else {
                &Block::AIR
            };
            assert_eq!(world.get_block(&DEST).id, block.id);
            assert!(live(world, &EntityType::COD).is_empty());
        }
        assert_eq!(gate.creatures.load(Relaxed), 4);
        assert_eq!(gate.actors.load(Relaxed), 3);
        world.set_block_state(&DEST, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        for action in [4, 6] {
            gate.action.store(action, Relaxed);
            let filled = ItemStack::new(1, &Item::COD_BUCKET);
            assert!(
                fire_dispenser(world, DEST.down(), Facing::Up, filled.clone()).are_equal(&filled)
            );
            assert!(live(world, &EntityType::ITEM).is_empty());
            assert_eq!(world.get_block(&DEST).id, Block::AIR.id);
            assert!(live(world, &EntityType::COD).is_empty());
        }
        gate.action.store(0, Relaxed);
        release(player, Hand::Right);
        assert_eq!(world.get_block(&DEST).id, Block::WATER.id);
        assert_eq!(live(world, &EntityType::COD).len(), 1);
        assert_eq!(player.inventory.held_item().item.id, Item::BUCKET.id);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_mob_module_keeps_the_filled_bucket_and_target_unchanged() -> Check {
    for modules in ["none", "villager_trading"] {
        run(modules, |server, world, [player, _]| {
            assert!(!server.content.entity(&EntityType::COD));
            if modules == "villager_trading" {
                assert!(server.content.item(&Item::COD_BUCKET));
            }
            let gate = Gate::install(server);
            let filled = ItemStack::new(1, &Item::COD_BUCKET);
            player.inventory.set_held_item(filled.clone());
            release(player, Hand::Right);
            assert!(player.inventory.held_item().are_equal(&filled));
            assert!(
                fire_dispenser(world, DEST.down(), Facing::Up, filled.clone()).are_equal(&filled)
            );
            assert!(live(world, &EntityType::ITEM).is_empty());
            assert_eq!(world.get_block(&DEST).id, Block::AIR.id);
            assert_eq!(gate.creatures.load(Relaxed), 0);
            assert!(live(world, &EntityType::COD).is_empty());
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_inventory_capture_rejects_a_cancelled_drop() -> Check {
    run("mob_cod", |server, world, [player, _]| {
        let fish = from_type(&EntityType::COD, SOURCE, world, Uuid::new_v4());
        assert!(world.spawn_entity(fish.clone()));
        player.gamemode.store(GameMode::Creative);
        player
            .inventory
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fill(ItemStack::new(64, &Item::STONE));
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::WATER_BUCKET));
        let gate = Gate::install(server);
        gate.action.store(8, Relaxed);
        collect(fish.as_ref(), player, Hand::Right);
        assert!(fish.get_entity().is_alive());
        assert!(live(world, &EntityType::ITEM).is_empty());
        gate.action.store(0, Relaxed);
        collect(fish.as_ref(), player, Hand::Right);
        assert!(!fish.get_entity().is_alive());
        assert_eq!(live(world, &EntityType::ITEM).len(), 1);
        assert_eq!(player.inventory.held_item().item.id, Item::WATER_BUCKET.id);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_dispenser_ejects_the_original_bucket_only_on_accepted_spawn() -> Check {
    run("mob_cod", |server, world, _| {
        let gate = Gate::install(server);
        world.set_block_state(&DEST, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);
        let mut filled = ItemStack::new(1, &Item::COD_BUCKET);
        filled.set_data_component(CustomNameImpl {
            name: TextComponent::text("Coral"),
        });
        gate.action.store(8, Relaxed);
        assert!(fire_dispenser(world, DEST.down(), Facing::Up, filled.clone()).are_equal(&filled));
        assert!(live(world, &EntityType::ITEM).is_empty());
        gate.action.store(0, Relaxed);
        assert!(fire_dispenser(world, DEST.down(), Facing::Up, filled.clone()).is_empty());
        let items = live(world, &EntityType::ITEM);
        assert_eq!(items.len(), 1);
        let ejected = items[0]
            .cast_any()
            .downcast_ref::<crate::entity::item::ItemEntity>()
            .ok_or("drop")?;
        assert!(
            ejected
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .are_equal(&filled)
        );
        assert_eq!(world.get_block(&DEST).id, Block::STONE.id);
        assert!(live(world, &EntityType::COD).is_empty());
        assert_eq!(gate.creatures.load(Relaxed), 0);
        Ok(())
    })
    .await
}

// BDS 1.26.63.1 sends variant 0 explicitly and unscaled dimensions for both ages.
#[tokio::test]
async fn axolotl_add_actor_preserves_all_colors_and_baby_scale() -> Check {
    use crate::entity::{ai::test_support::world, bedrock_actor_spawn_packet};
    use sculith_protocol::{
        bedrock::client::{
            add_actor::CAddActor,
            set_actor_data::{MetadataValue, entity_data_flag, entity_data_key},
        },
        serial::{PacketRead, PacketWrite},
    };
    let root = tempfile::tempdir()?;
    let level = world(&root);
    let actor = from_type(&EntityType::AXOLOTL, SOURCE, &level, Uuid::new_v4());
    let mob = actor
        .cast_any()
        .downcast_ref::<AxolotlEntity>()
        .ok_or("no axolotl")?;
    for (variant, expected) in [
        (AxolotlVariant::Lucy, 0),
        (AxolotlVariant::Wild, 3),
        (AxolotlVariant::Gold, 2),
        (AxolotlVariant::Cyan, 1),
        (AxolotlVariant::Blue, 4),
    ] {
        mob.set_variant(variant);
        for (age, scale) in [(-1800, 0.5f32), (0, 1.0f32)] {
            mob.set_age(age);
            for current in [false, true] {
                let mut bytes = Vec::new();
                bedrock_actor_spawn_packet(actor.as_ref(), current).write(&mut bytes)?;
                let mut input = bytes.as_slice();
                let packet = CAddActor::read(&mut input)?;
                assert!(input.is_empty());
                assert_eq!(packet.actor_type, "minecraft:axolotl");
                let data = &packet.actor_data.0;
                assert!(
                    matches!(data.get(&entity_data_key::VARIANT),Some(MetadataValue::Int(actual)) if *actual == expected)
                );
                let Some(MetadataValue::Int64(flags)) = data.get(&entity_data_key::FLAGS) else {
                    return Err("missing flags".into());
                };
                assert_eq!(flags & (1i64 << entity_data_flag::BABY) != 0, age < 0);
                for (key, value) in [
                    (entity_data_key::SCALE, scale),
                    (entity_data_key::WIDTH, 0.75),
                    (entity_data_key::HEIGHT, 0.42),
                ] {
                    assert!(
                        matches!(data.get(&key), Some(MetadataValue::Float(actual)) if actual.to_bits() == value.to_bits())
                    );
                }
            }
        }
    }
    level.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_build_denial_keeps_the_bucket_and_old_variant_tags_still_load() -> Check {
    run("all", |server, world, [player, _]| {
        server.permission_manager.set_permission(
            player.gameprofile.id,
            crate::world::BUILD_MARKER_BYPASS,
            false,
        );
        let gate = Gate::install(server);
        gate.action.store(9, Relaxed);
        let marker = BlockPos::new(9, 25, 10);
        world.set_block_state(
            &marker,
            Block::ALLOW.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let bucket = ItemStack::new(1, &Item::COD_BUCKET);
        player.inventory.set_held_item(bucket.clone());
        release(player, Hand::Right);
        assert_eq!(world.get_block(&marker).id, Block::DENY.id);
        assert!(player.inventory.held_item().are_equal(&bucket));
        assert_eq!(world.get_block(&DEST).id, Block::AIR.id);
        assert!(live(world, &EntityType::COD).is_empty());
        gate.action.store(0, Relaxed);
        world.set_block_state(
            &marker,
            Block::ALLOW.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        for (typed, expected) in [(false, AxolotlVariant::Wild), (true, AxolotlVariant::Cyan)] {
            let mut old = ItemStack::new(1, &Item::AXOLOTL_BUCKET);
            let mut data = NbtCompound::new();
            data.put_int("Variant", 1);
            old.set_data_component(BucketEntityDataImpl { nbt: Some(data) });
            if typed {
                old.set_data_component(AxolotlVariantImpl {
                    value: "cyan".into(),
                });
            }
            player.inventory.set_held_item(old);
            release(player, Hand::Right);
            assert_eq!(player.inventory.held_item().item.id, Item::BUCKET.id);
            let actors = live(world, &EntityType::AXOLOTL);
            assert_eq!(actors.len(), 1);
            let axolotl = actors[0]
                .cast_any()
                .downcast_ref::<AxolotlEntity>()
                .ok_or("no axolotl")?;
            assert_eq!(axolotl.get_variant(), expected);
            actors[0].get_entity().remove();
        }
        Ok(())
    })
    .await
}

#[derive(Default)]
struct LoveGate {
    feeder: std::sync::Weak<Player>,
    action: AtomicU8,
    calls: AtomicU8,
}

impl EventHandler<EntityEnterLoveModeEvent> for LoveGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityEnterLoveModeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.calls.fetch_add(1, Relaxed);
            match self.action.load(Relaxed) {
                1 => event.cancelled = true,
                2 => {
                    if let Some(actor) = self.feeder.upgrade()
                        && event.human_entity_id == Some(actor.entity_id())
                    {
                        actor
                            .inventory
                            .set_stack_in_hand(Hand::Left, ItemStack::new(3, &Item::EMERALD));
                    }
                }
                _ => event.ticks_in_love = 311,
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn axolotl_feeding_checks_love_permission_before_returning_water() -> Check {
    run("mob_axolotl", |server, world, [_, java]| {
        let actor = from_type(&EntityType::AXOLOTL, SOURCE, world, Uuid::new_v4());
        assert!(world.spawn_entity(actor.clone()));
        let axolotl = actor
            .cast_any()
            .downcast_ref::<AxolotlEntity>()
            .ok_or("axolotl")?;
        let handler = Arc::new(LoveGate {
            feeder: Arc::downgrade(java),
            ..LoveGate::default()
        });
        server
            .plugin_manager
            .register::<EntityEnterLoveModeEvent, _>(handler.clone(), EventPriority::Normal, true);
        let other_hand = ItemStack::new(1, &Item::TROPICAL_FISH_BUCKET);
        java.inventory.set_held_item(other_hand.clone());
        collect(actor.as_ref(), java, Hand::Left);
        assert!(java.inventory.held_item().are_equal(&other_hand));
        assert!(!axolotl.mob_entity.is_in_love());
        let uses = || {
            java.get_stat(
                StatisticCategory::Used,
                i32::from(Item::TROPICAL_FISH_BUCKET.id),
            )
        };
        let before = uses();
        let untouched = ItemStack::new(2, &Item::DIAMOND);
        java.inventory.set_held_item(untouched.clone());
        for action in [1, 2, 0] {
            handler.action.store(action, Relaxed);
            let food = ItemStack::new(1, &Item::TROPICAL_FISH_BUCKET);
            java.inventory.set_stack_in_hand(Hand::Left, food.clone());
            collect(actor.as_ref(), java, Hand::Left);
            let expected = match action {
                1 => food,
                2 => ItemStack::new(3, &Item::EMERALD),
                _ => ItemStack::new(1, &Item::WATER_BUCKET),
            };
            assert!(
                java.inventory
                    .get_stack_in_hand(Hand::Left)
                    .are_equal(&expected)
            );
            assert!(java.inventory.held_item().are_equal(&untouched));
            assert_eq!(axolotl.mob_entity.is_in_love(), action == 0);
            assert_eq!(uses(), before + i32::from(action == 0));
            assert!(actor.get_entity().is_alive());
        }
        assert_eq!(handler.calls.load(Relaxed), 3);
        assert_eq!(axolotl.mob_entity.love_ticks.load(Relaxed), 311);
        assert_eq!(axolotl.mob_entity.breeder.load(), Some(java.gameprofile.id));
        assert!(live(world, &EntityType::TROPICAL_FISH).is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn baby_axolotl_growth_returns_water_once_and_respects_age_lock() -> Check {
    run("mob_axolotl", |server, world, [bedrock, _]| {
        let actor = from_type(&EntityType::AXOLOTL, SOURCE, world, Uuid::new_v4());
        let baby = actor
            .cast_any()
            .downcast_ref::<AxolotlEntity>()
            .ok_or("baby")?;
        baby.set_age(-4000);
        assert!(world.spawn_entity(actor.clone()));
        let handler = Arc::new(LoveGate::default());
        server
            .plugin_manager
            .register::<EntityEnterLoveModeEvent, _>(handler.clone(), EventPriority::Normal, true);
        let food = ItemStack::new(1, &Item::TROPICAL_FISH_BUCKET);
        bedrock.inventory.set_held_item(food.clone());
        baby.set_age_locked(true);
        collect(actor.as_ref(), bedrock, Hand::Right);
        assert_eq!(baby.get_age(), -4000);
        assert!(bedrock.inventory.held_item().are_equal(&food));
        baby.set_age_locked(false);
        collect(actor.as_ref(), bedrock, Hand::Right);
        assert_eq!(baby.get_age(), -3600);
        assert!(
            bedrock
                .inventory
                .held_item()
                .are_equal(&ItemStack::new(1, &Item::WATER_BUCKET))
        );
        bedrock.gamemode.store(GameMode::Creative);
        bedrock.inventory.set_held_item(food.clone());
        for _ in 0..2 {
            collect(actor.as_ref(), bedrock, Hand::Right);
        }
        let water_count = bedrock
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|item| item.item.id == Item::WATER_BUCKET.id)
            .count();
        assert_eq!(water_count, 1);
        assert!(bedrock.inventory.held_item().are_equal(&food));
        assert_eq!(handler.calls.load(Relaxed), 0);
        assert!(!baby.mob_entity.is_in_love());
        assert!(actor.get_entity().is_alive());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_axolotl_does_not_use_an_enabled_fish_bucket() -> Check {
    run("mob_tropical_fish", |server, world, [player, _]| {
        assert!(server.content.item(&Item::TROPICAL_FISH_BUCKET));
        let actor = from_type(&EntityType::AXOLOTL, SOURCE, world, Uuid::new_v4());
        assert!(!world.spawn_entity(actor.clone()));
        // A stale target can still be referenced by a queued packet.
        let food = ItemStack::new(1, &Item::TROPICAL_FISH_BUCKET);
        player.inventory.set_held_item(food.clone());
        collect(actor.as_ref(), player, Hand::Right);
        assert!(player.inventory.held_item().are_equal(&food));
        let axolotl = actor
            .cast_any()
            .downcast_ref::<AxolotlEntity>()
            .ok_or("axolotl")?;
        assert!(!axolotl.mob_entity.is_in_love());
        Ok(())
    })
    .await
}

fn bedrock_click(player: &Arc<Player>, target: BlockPos, stack: &ItemStack, trigger: u8) -> Check {
    use sculith_protocol::{
        bedrock::{
            network_item::NetworkItemDescriptor,
            server::inventory_transaction::{
                HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
            },
        },
        codec::{var_int::VarInt, var_uint::VarUInt},
    };
    let client = player.client.bedrock().ok_or("Bedrock session")?;
    let state = player.world().get_block_state_id(&target);
    client.handle_inventory_action(
        player,
        SInventoryTransaction {
            legacy_request_id: VarInt(0),
            legacy_set_item_slots: vec![],
            has_value: false,
            actions: vec![],
            transaction_type: VarUInt(2),
            transaction_data: TransactionData::UseItem(UseItemTransactionData {
                action_type: VarInt(0),
                trigger_type: trigger,
                block_position: target,
                block_face: 1,
                hot_bar_slot: VarInt(i32::from(player.inventory.get_selected_slot())),
                hand: HandSlot::Mainhand,
                item_in_hand: NetworkItemDescriptor::for_protocol(
                    stack,
                    client.protocol_version.load(Relaxed) == 2225,
                ),
                player_position: player.position().to_f32_lossy(),
                click_position: Vector3::new(0.5, 1.0, 0.5),
                block_runtime_id: VarUInt(BlockState::to_be_network_id(state)),
                client_prediction: 1,
                client_cooldown_state: 0,
            }),
        },
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bedrock_block_click_empties_a_captured_bucket_once_then_can_pick_up_its_water() -> Check {
    run("mob_axolotl", |_, world, [player, _]| {
        let support = BlockPos::floored_v(player.position()).offset(Vector3::new(2, 0, 0));
        let destination = support.up();
        world.set_block_state(
            &support,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        world.set_block_state(
            &destination,
            Block::AIR.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let original = from_type(&EntityType::AXOLOTL, SOURCE, world, Uuid::new_v4());
        original
            .cast_any()
            .downcast_ref::<AxolotlEntity>()
            .ok_or("axolotl")?
            .set_variant(AxolotlVariant::Blue);
        assert!(world.spawn_entity(original.clone()));
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::WATER_BUCKET));
        collect(original.as_ref(), player, Hand::Right);
        let full = player.inventory.held_item();
        assert_eq!(full.item.id, Item::AXOLOTL_BUCKET.id);

        bedrock_click(player, support, &full, 2)?;
        assert!(live(world, &EntityType::AXOLOTL).is_empty());
        assert!(player.inventory.held_item().are_equal(&full));
        bedrock_click(player, support, &full, 1)?;
        let empty = player.inventory.held_item();
        assert_eq!(empty.item.id, Item::BUCKET.id);
        assert_eq!(
            world.get_block_state_id(&destination),
            Block::WATER.default_state.id
        );
        bedrock_click(player, support, &full, 1)?;
        let spawned = live(world, &EntityType::AXOLOTL);
        assert_eq!(spawned.len(), 1);
        assert_eq!(
            BlockPos::floored_v(spawned[0].get_entity().pos.load()),
            destination
        );
        let axolotl = spawned[0]
            .cast_any()
            .downcast_ref::<AxolotlEntity>()
            .ok_or("released mob")?;
        assert_eq!(axolotl.get_variant(), AxolotlVariant::Blue);
        bedrock_click(player, destination, &empty, 1)?;
        assert_eq!(player.inventory.held_item().item.id, Item::WATER_BUCKET.id);
        assert_ne!(
            world.get_block_state_id(&destination),
            Block::WATER.default_state.id
        );
        Ok(())
    })
    .await
}
