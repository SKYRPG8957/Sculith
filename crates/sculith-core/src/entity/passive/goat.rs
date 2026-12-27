use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use rand::RngExt;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::Sound;
use sculith_data::tag::{self, Taggable};
use sculith_data::{BlockState, attributes::Attributes};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{MetadataValue, entity_data_key};
use sculith_util::math::position::BlockPos;

use crate::entity::{
    Entity, EntityBase,
    ageable::{AgeableData, AgeableMob},
    ai::brain::{
        Brain,
        memory::{PackedMemories, types::RAM_COOLDOWN_TICKS},
    },
    ai::goal::{
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_parent::FollowParentGoal,
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        tempt::TemptGoal, wander_around::WanderAroundGoal,
    },
    mob::{
        Mob, MobEntity, MobMetadata,
        spawn::{EntitySpawnReason, SpawnGroupData},
    },
    passive::animal::Animal,
    player::Player,
};
use crate::item::items::bucket::milk;

use crate::world::World;

mod ram;

pub struct GoatEntity {
    pub mob_entity: MobEntity,
    pub ageable_data: AgeableData,
    pub is_screaming: AtomicBool,
    pub has_left_horn: AtomicBool,
    pub has_right_horn: AtomicBool,
}

impl GoatEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let goat = Self {
            mob_entity,
            ageable_data: AgeableData::default(),
            is_screaming: AtomicBool::new(false),
            has_left_horn: AtomicBool::new(true),
            has_right_horn: AtomicBool::new(true),
        };
        let mob_arc = Arc::new(goat);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, EscapeDangerGoal::new(2.0));
            goal_selector.add_goal(2, BreedGoal::new(1.0));
            goal_selector.add_goal(
                3,
                Box::new(TemptGoal::with_tag(
                    1.25,
                    &tag::Item::MINECRAFT_GOAT_FOOD,
                    false,
                )),
            );
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.25)));
            goal_selector.add_goal(5, Box::<ram::RamGoal>::default());
            goal_selector.add_goal(6, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                7,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(8, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc.reset_ram_cooldown(false);
        mob_arc
    }

    #[must_use]
    pub fn is_screaming(&self) -> bool {
        self.is_screaming.load(Ordering::Relaxed)
    }

    pub fn set_screaming(&self, screaming: bool) {
        self.is_screaming.store(screaming, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_IS_SCREAMING_GOAT,
            screaming,
        );
    }

    #[must_use]
    pub fn has_left_horn(&self) -> bool {
        self.has_left_horn.load(Ordering::Relaxed)
    }

    pub fn set_has_left_horn(&self, has_horn: bool) {
        if self.has_left_horn.swap(has_horn, Ordering::Relaxed) != has_horn {
            self.publish_horns();
        }
    }

    #[must_use]
    pub fn has_right_horn(&self) -> bool {
        self.has_right_horn.load(Ordering::Relaxed)
    }

    pub fn set_has_right_horn(&self, has_horn: bool) {
        if self.has_right_horn.swap(has_horn, Ordering::Relaxed) != has_horn {
            self.publish_horns();
        }
    }

    fn visible_horns(&self) -> i32 {
        if self.is_baby() {
            0
        } else {
            i32::from(self.has_left_horn()) + i32::from(self.has_right_horn())
        }
    }

    fn publish_horns(&self) {
        let entity = self.get_entity();
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_HAS_LEFT_HORN,
            self.has_left_horn(),
        );
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_HAS_RIGHT_HORN,
            self.has_right_horn(),
        );
        MobMetadata::new()
            .with_bedrock_data(
                entity_data_key::GOAT_HORN_COUNT,
                MetadataValue::Int(self.visible_horns()),
            )
            .send_to_viewers(entity);
    }
}

impl AgeableMob for GoatEntity {
    fn age_boundary_reached(&self) {
        self.mob_entity.living_entity.set_attribute_base(
            &Attributes::ATTACK_DAMAGE,
            if self.is_baby() { 1.0 } else { 2.0 },
        );
    }

    fn get_ageable_data(&self) -> &AgeableData {
        &self.ageable_data
    }
}

impl Animal for GoatEntity {
    fn get_breed_offspring(&self, partner: &dyn EntityBase) -> Arc<dyn EntityBase> {
        let entity = self.get_entity();
        let child = Self::new(Entity::new(
            entity.world.load_full(),
            entity.pos.load(),
            &EntityType::GOAT,
        ));
        let parent = if self.get_random().random::<bool>() {
            self.is_screaming()
        } else {
            partner
                .cast_any()
                .downcast_ref::<Self>()
                .is_some_and(Self::is_screaming)
        };
        child.set_screaming(parent || self.get_random().random::<f64>() < 0.02);
        child
    }

    fn play_eating_sound(&self) {
        let sound = if self.is_screaming() {
            Sound::EntityGoatScreamingEat
        } else {
            Sound::EntityGoatEat
        };
        let pitch = 0.8 + self.get_random().random::<f32>() * 0.4;
        self.play_entity_sound(sound, 1.0, pitch);
    }

    fn is_food(&self, item_stack: &ItemStack) -> bool {
        item_stack.item.has_tag(&tag::Item::MINECRAFT_GOAT_FOOD)
    }
}

impl Mob for GoatEntity {
    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        _reason: EntitySpawnReason,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        let group = self.default_finalize_spawn(world, group_data);
        let mut rng = self.get_random();
        self.set_screaming(rng.random::<f64>() < 0.02);
        if !self.is_baby() && rng.random::<f32>() < 0.1 {
            if rng.random::<bool>() {
                self.set_has_left_horn(false);
            } else {
                self.set_has_right_horn(false);
            }
        }
        group
    }

    fn make_brain(&self, packed: &PackedMemories) -> Brain {
        let mut brain = Brain::default();
        brain.register_memory(RAM_COOLDOWN_TICKS.id());
        brain.load_packed(packed);
        brain
    }

    fn custom_server_ai_step(&self, _caller: &dyn EntityBase) {
        self.mob_entity.with_brain(self, |brain| {
            if let Some(remaining) = brain.get(RAM_COOLDOWN_TICKS).copied() {
                if remaining <= 1 {
                    brain.erase(RAM_COOLDOWN_TICKS.id());
                } else {
                    brain.set(RAM_COOLDOWN_TICKS, remaining - 1);
                }
            }
        });
    }

    fn mob_metadata(&self) -> Option<MobMetadata> {
        let mut meta = MobMetadata::new().with_bedrock_data(
            entity_data_key::GOAT_HORN_COUNT,
            MetadataValue::Int(self.visible_horns()),
        );
        if self.mob_entity.is_no_ai() {
            meta = meta.no_ai(true);
        }
        Some(meta)
    }

    fn calculate_fall_damage(&self, fall_distance: f32, damage_modifier: f32) -> i32 {
        self.mob_entity
            .living_entity
            .base_fall_damage(fall_distance, damage_modifier)
            - 10
    }

    fn mob_play_step_sound(&self, _pos: &BlockPos, _state: &BlockState) {
        self.play_entity_sound(Sound::EntityGoatStep, 0.15, 1.0);
    }

    fn as_ageable(&self) -> Option<&dyn AgeableMob> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("IsScreamingGoat", self.is_screaming());
        nbt.put_bool("HasLeftHorn", self.has_left_horn());
        nbt.put_bool("HasRightHorn", self.has_right_horn());
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(screaming) = nbt.get_bool("IsScreamingGoat") {
            self.set_screaming(screaming);
        }
        if self.is_screaming() && nbt.get_compound("Brain").is_none() {
            self.reset_ram_cooldown(false);
        }
        if let Some(left) = nbt.get_bool("HasLeftHorn") {
            self.set_has_left_horn(left);
        }
        if let Some(right) = nbt.get_bool("HasRightHorn") {
            self.set_has_right_horn(right);
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        let is_baby = entity.age.load(Ordering::Relaxed) < 0;
        if is_baby {
            entity.set_synced_data(sculith_data::tracked_data::goat::DATA_BABY_ID, true);
        }
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_IS_SCREAMING_GOAT,
            self.is_screaming(),
        );
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_HAS_LEFT_HORN,
            self.has_left_horn(),
        );
        entity.set_synced_data(
            sculith_data::tracked_data::goat::DATA_HAS_RIGHT_HORN,
            self.has_right_horn(),
        );
    }

    fn mob_interact_with_hand(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: sculith_util::Hand,
    ) -> Option<bool> {
        milk::in_hand(self, player, stack, hand)
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let item = item_stack.get_item();
        if item == &Item::BUCKET {
            return milk::fill(self, player, item_stack, None);
        }
        self.animal_interact(player, item_stack)
    }
}

#[cfg(test)]
mod milking_tests {
    use crate::{
        entity::{EntityBase, player::Player, r#type::from_type},
        net::bedrock::mixed_content_session,
        plugin::{
            BoxFuture, EventHandler, EventPriority,
            api::events::entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
        },
        server::Server,
        world::World,
    };
    use sculith_data::{entity::EntityType, item::Item, item_stack::ItemStack};
    use sculith_util::{GameMode, Hand, math::vector3::Vector3};
    use std::sync::{
        Arc, PoisonError, Weak,
        atomic::{AtomicU8, Ordering},
    };
    use uuid::Uuid;

    fn animal(world: &Arc<World>, kind: &'static EntityType) -> Arc<dyn EntityBase> {
        from_type(kind, Vector3::new(11.0, 100.0, 10.5), world, Uuid::new_v4())
    }

    // Both packet handlers commit the returned hand. Java uses the selected
    // hotbar slot when an entity does not handle the packet hand explicitly.
    fn use_bucket(
        server: &Server,
        player: &Arc<Player>,
        target: &Arc<dyn EntityBase>,
        mut hand: Hand,
    ) {
        let mut held = player.inventory.get_stack_in_hand(hand);
        let handled = target
            .interact_with_hand(player, &mut held, hand)
            .unwrap_or_else(|| {
                hand = Hand::Right;
                held = player.inventory.held_item();
                target.interact(player, &mut held)
            });
        if !handled {
            server
                .item_registry
                .use_on_entity(&mut held, player, target.clone());
        }
        player.inventory.set_stack_in_hand(hand, held);
    }

    fn milk_count(player: &Player) -> usize {
        player
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|s| s.item == &Item::MILK_BUCKET)
            .map(|s| usize::from(s.item_count))
            .sum()
    }

    #[tokio::test]
    async fn milking_uses_the_packet_hand_and_only_enabled_adults() -> std::io::Result<()> {
        for (selection, active) in [
            ("none", false),
            ("entity.goat,entity.cow,entity.mooshroom,item.bucket", false),
            ("all", true),
        ] {
            let root = tempfile::tempdir()?;
            crate::content::install_for_test(&root)?;
            let (server, world, [bedrock, java], client) =
                mixed_content_session(&root, selection).await;
            for kind in [&EntityType::GOAT, &EntityType::COW, &EntityType::MOOSHROOM] {
                let target = animal(&world, kind);
                assert_eq!(world.spawn_entity(target.clone()), selection != "none");
                for (player, hand) in [(&bedrock, Hand::Right), (&java, Hand::Left)] {
                    player
                        .inventory
                        .set_stack_in_hand(hand, ItemStack::new(1, &Item::BUCKET));
                    use_bucket(&server, player, &target, hand);
                    let held = player.inventory.get_stack_in_hand(hand);
                    assert_eq!(
                        held.item,
                        if active {
                            &Item::MILK_BUCKET
                        } else {
                            &Item::BUCKET
                        },
                        "{selection}/{}",
                        kind.resource_name
                    );
                    assert_eq!(held.item_count, 1);
                }
                assert!(java.inventory.held_item().is_empty());
                assert!(
                    target
                        .get_mob()
                        .is_some_and(crate::entity::mob::Mob::spawn_as_baby)
                );
                bedrock
                    .inventory
                    .set_held_item(ItemStack::new(1, &Item::BUCKET));
                use_bucket(&server, &bedrock, &target, Hand::Right);
                assert_eq!(bedrock.inventory.held_item().item, &Item::BUCKET);
            }
            world.players.store(Arc::default());
            client.close().await;
            server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn stacked_buckets_and_creative_milking_give_one_result() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&root, "entity.goat,item.bucket,item.milk_bucket").await;
        let goat = animal(&world, &EntityType::GOAT);
        assert!(world.spawn_entity(goat.clone()));
        bedrock
            .inventory
            .set_held_item(ItemStack::new(3, &Item::BUCKET));
        use_bucket(&server, &bedrock, &goat, Hand::Right);
        let held = bedrock.inventory.held_item();
        assert_eq!((held.item, held.item_count), (&Item::BUCKET, 2));
        assert_eq!(milk_count(&bedrock), 1);

        java.inventory
            .set_held_item(ItemStack::new(3, &Item::BUCKET));
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::BUCKET));
        use_bucket(&server, &java, &goat, Hand::Left);
        assert_eq!(java.inventory.off_hand_item().item, &Item::MILK_BUCKET);
        use_bucket(&server, &java, &goat, Hand::Left);
        assert_eq!(java.inventory.held_item().item_count, 3);
        assert_eq!(milk_count(&java), 0);
        java.gamemode.store(GameMode::Creative);
        use_bucket(&server, &java, &goat, Hand::Right);
        assert_eq!(milk_count(&java), 0);
        java.inventory
            .set_stack_in_hand(Hand::Left, ItemStack::EMPTY.clone());
        java.inventory
            .set_held_item(ItemStack::new(3, &Item::BUCKET));
        for _ in 0..2 {
            use_bucket(&server, &java, &goat, Hand::Right);
        }
        assert_eq!(java.inventory.held_item().item_count, 3);
        assert_eq!(milk_count(&java), 1);
        java.inventory
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fill_with(|| ItemStack::new(64, &Item::STONE));
        java.inventory
            .set_held_item(ItemStack::new(3, &Item::BUCKET));
        use_bucket(&server, &java, &goat, Hand::Right);
        assert_eq!(java.inventory.held_item().item_count, 3);
        assert_eq!(milk_count(&java), 0);
        assert!(
            world
                .entities
                .load()
                .iter()
                .all(|e| e.get_item_entity().is_none())
        );
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    struct DropRule {
        phase: AtomicU8,
        owner: Weak<Player>,
    }

    impl EventHandler<ItemSpawnEvent> for DropRule {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut ItemSpawnEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event.cancelled = self.phase.load(Ordering::Relaxed) == 1;
            })
        }
    }

    impl EventHandler<EntitySpawnEvent> for DropRule {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntitySpawnEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let phase = self.phase.load(Ordering::Relaxed);
                event.cancelled = phase == 2;
                if phase == 3
                    && let Some(player) = self.owner.upgrade()
                {
                    assert!(player.inventory.main_inventory.try_write().is_ok());
                    player
                        .inventory
                        .set_held_item(ItemStack::new(1, &Item::STONE));
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_inventory_milking_commits_only_after_both_spawn_hooks() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [player, _java], client) = mixed_content_session(&root, "all").await;
        let cow = animal(&world, &EntityType::COW);
        assert!(world.spawn_entity(cow.clone()));
        let rule = Arc::new(DropRule {
            phase: AtomicU8::new(0),
            owner: Arc::downgrade(&player),
        });
        server.plugin_manager.register::<ItemSpawnEvent, _>(
            rule.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            rule.clone(),
            EventPriority::Normal,
            true,
        );
        player
            .inventory
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fill_with(|| ItemStack::new(64, &Item::STONE));
        for phase in [1, 2, 3, 0] {
            rule.phase.store(phase, Ordering::Relaxed);
            player
                .inventory
                .set_held_item(ItemStack::new(3, &Item::BUCKET));
            use_bucket(&server, &player, &cow, Hand::Right);
            let hand = player.inventory.held_item();
            let expected = match phase {
                0 => (&Item::BUCKET, 2),
                3 => (&Item::STONE, 1),
                _ => (&Item::BUCKET, 3),
            };
            assert_eq!((hand.item, hand.item_count), expected);
            let entities = world.entities.load();
            let mut drops = entities.iter().filter_map(|e| e.get_item_entity());
            if phase == 0 {
                let item = drops
                    .next()
                    .ok_or_else(|| std::io::Error::other("missing milk drop"))?;
                let stack = item
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                assert_eq!((stack.item, stack.item_count), (&Item::MILK_BUCKET, 1));
            }
            assert!(drops.next().is_none());
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod ram_tests;
