use std::sync::{Arc, atomic::Ordering};

use sculith_data::dye_color::DyeColor;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::particle::Particle;
use sculith_data::tag;
use sculith_inventory::Inventory;
use sculith_inventory::crafting::crafting_inventory::CraftingInventory;
use sculith_inventory::crafting::crafting_screen_handler::match_crafting_recipe;
use sculith_inventory::crafting::recipe_provider::RecipeProvider;

use crate::entity::{
    EntityBase,
    ageable::AgeableMob,
    mob::{Mob, MobEntity},
    player::Player,
    r#type::from_type,
};
use crate::world::World;
use rand::RngExt;
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_util::math::vector3::Vector3;

pub(crate) fn finish_love(mob_entity: &MobEntity, player: &Player, ticks: i32) {
    mob_entity.set_love_ticks(ticks, Some(player.gameprofile.id));
    let entity = &mob_entity.living_entity.entity;
    entity.world.load().send_entity_status(
        entity,
        sculith_data::entity::EntityStatus::InLoveHearts,
        ActorEventID::InLoveHearts,
    );
}

pub(crate) fn grow_after_feeding(mob_entity: &MobEntity, ageable: &dyn AgeableMob) {
    ageable.age_up(
        crate::entity::ageable::get_speed_up_seconds_when_feeding(
            ageable.get_age().saturating_neg(),
        ),
        true,
    );

    let entity = &mob_entity.living_entity.entity;
    entity.world.load().spawn_particle(
        entity.pos.load() + Vector3::new(0.0, f64::from(entity.height()), 0.0),
        Vector3::new(0.5, 0.5, 0.5),
        1.0,
        7,
        Particle::HappyVillager,
    );
}

pub trait Animal: Mob {
    fn is_food(&self, item_stack: &ItemStack) -> bool;

    fn get_breed_offspring(&self, _partner: &dyn EntityBase) -> Arc<dyn EntityBase> {
        let entity = self.get_entity();
        from_type(
            entity.entity_type,
            entity.pos.load(),
            &entity.world.load(),
            uuid::Uuid::new_v4(),
        )
    }

    /// `false` for animals whose breeding spawns no baby right away, like frogs laying spawn.
    fn spawns_offspring(&self) -> bool {
        true
    }

    /// Runs instead of spawning a baby when [`Self::spawns_offspring`] is `false`.
    /// `brain` is set when the animal's own brain behavior bred it.
    fn on_bred_without_offspring(&self, _brain: Option<&mut crate::entity::ai::brain::BrainState>) {
    }

    fn can_fall_in_love(&self) -> bool {
        !self.get_mob_entity().is_in_love()
    }

    /// Whether breeding broadcasts the love hearts entity event.
    fn shows_breeding_hearts(&self) -> bool {
        true
    }

    /// Extra partner checks on top of the type and love checks in `BreedGoal`.
    fn can_mate(&self, _partner: &dyn EntityBase) -> bool {
        true
    }

    /// Returns `false` when a plugin cancels.
    fn set_in_love(&self, player: &Arc<Player>) -> bool {
        let Some(ticks) = self.approve_love(Some(player.entity_id()), 600) else {
            return false;
        };
        finish_love(self.get_mob_entity(), player, ticks);
        true
    }

    /// Animals prefer grass, then bright spots.
    fn animal_walk_target_value(&self, pos: &sculith_util::math::position::BlockPos) -> f32 {
        let world = self.get_mob_entity().living_entity.entity.world.load();
        if world.get_block(&pos.down()).id == sculith_data::Block::GRASS_BLOCK.id {
            return 10.0;
        }
        world.get_pathfinding_cost_from_light_levels(pos)
    }

    fn play_eating_sound(&self) {}

    fn write_animal_nbt(&self, nbt: &mut sculith_nbt::compound::NbtCompound) {
        let mob_entity = self.get_mob_entity();
        // The live breeding timer is separate from growth. Vanilla stores the
        // remaining wait in positive Age, which already ticks down after load.
        let cooldown = mob_entity.breeding_cooldown.load(Ordering::Relaxed);
        if cooldown > 0
            && nbt
                .get_int("Age")
                .is_some_and(|age| (0..cooldown).contains(&age))
        {
            nbt.put_int("Age", cooldown);
        }
        let in_love = mob_entity.love_ticks.load(Ordering::Relaxed);
        nbt.put_int("InLove", in_love);
        if let Some(uuid) = mob_entity.breeder.load() {
            nbt.put_uuid("LoveCause", uuid);
        }
    }

    fn read_animal_nbt(&self, nbt: &sculith_nbt::compound::NbtCompound) {
        let mob_entity = self.get_mob_entity();
        if nbt.get_int("Age").is_some() {
            // Applying a complete record to a live animal replaces the old timer, too.
            mob_entity.breeding_cooldown.store(0, Ordering::Relaxed);
        }
        let in_love = nbt.get_int("InLove").unwrap_or(0);
        let love_cause = nbt.get_uuid("LoveCause");
        mob_entity.set_love_ticks(in_love, love_cause);
    }

    fn animal_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let mob_entity = self.get_mob_entity();
        if self.is_food(item_stack) {
            if mob_entity.is_breeding_ready() && self.can_fall_in_love() {
                if !self.set_in_love(player) {
                    return false;
                }
                item_stack.decrement_unless_creative(player.gamemode.load(), 1);
                self.play_eating_sound();
                return true;
            }

            if let Some(ageable) = self.as_ageable()
                && ageable.can_age_up()
            {
                item_stack.decrement_unless_creative(player.gamemode.load(), 1);
                grow_after_feeding(mob_entity, ageable);
                self.play_eating_sound();
                return true;
            }
        }

        mob_entity.mob_interact(player, item_stack, self.can_be_leashed())
    }
}

#[must_use]
pub fn get_dye_color_from_item(item: &sculith_data::item::Item) -> Option<u8> {
    use sculith_data::data_component::DataComponent;
    use sculith_data::data_component_impl::{DyeImpl, get};

    for (id, component) in item.components {
        if *id == DataComponent::Dye {
            return Some(get::<DyeImpl>(*component).color.id());
        }
    }
    None
}

fn find_color_mix_in_recipes(
    world: &World,
    color1: DyeColor,
    color2: DyeColor,
) -> Option<DyeColor> {
    let dye_items = |color: DyeColor| {
        tag::Item::C_DYES
            .1
            .iter()
            .filter_map(|id| Item::from_id(*id))
            .filter(move |item| get_dye_color_from_item(item) == Some(color.id()))
    };
    let server = world.server.upgrade();
    let provider = server
        .as_ref()
        .map(|server| server.recipe_manager.as_ref() as &dyn RecipeProvider);
    for dye1 in dye_items(color1) {
        for dye2 in dye_items(color2) {
            let input = CraftingInventory::new(2, 1);
            input.set_stack(0, ItemStack::new(1, dye1));
            input.set_stack(1, ItemStack::new(1, dye2));
            if let Some(result) = match_crafting_recipe(&input, provider)
                && let Some(item) = Item::from_registry_key(&result.item_id)
                && let Some(color) = get_dye_color_from_item(item)
            {
                return Some(DyeColor::from(color));
            }
        }
    }
    None
}

#[must_use]
pub fn get_mixed_color(world: &World, color1: DyeColor, color2: DyeColor) -> DyeColor {
    find_color_mix_in_recipes(world, color1, color2).unwrap_or_else(|| {
        if rand::rng().random::<bool>() {
            color1
        } else {
            color2
        }
    })
}

/// Base experience of animals and water creatures, rolled on every death.
pub fn experience_reward<M: Mob + ?Sized>(mob: &M) -> u32 {
    1 + mob.get_random().random_range(0..3)
}

#[cfg(test)]
mod tests {
    use crate::{
        entity::{
            Entity, EntityBase, ageable::AgeableMob, ai::goal::breed::BreedGoal,
            passive::pig::PigEntity,
        },
        net::bedrock::mixed_content_session,
        plugin::{
            BoxFuture, EventHandler, EventPriority,
            api::events::entity::entity_enter_love_mode::EntityEnterLoveModeEvent,
        },
        server::Server,
    };
    use sculith_data::{entity::EntityType, item::Item, item_stack::ItemStack};
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::{GameMode, math::vector3::Vector3};
    use std::sync::Arc;

    struct FeedRule(i32);

    impl EventHandler<EntityEnterLoveModeEvent> for FeedRule {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntityEnterLoveModeEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event.cancelled = event.human_entity_id == Some(self.0);
                event.ticks_in_love = 81;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_feeding_keeps_food_and_another_player_can_still_feed() -> std::io::Result<()>
    {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&root, "entity.pig,item.carrot").await;
        server.plugin_manager.register(
            Arc::new(FeedRule(bedrock.entity_id())),
            EventPriority::Normal,
            true,
        );
        let pig = PigEntity::new(Entity::new(
            world.clone(),
            Vector3::new(11.0, 100.0, 10.5),
            &EntityType::PIG,
        ));
        assert!(world.spawn_entity(pig.clone()));
        let mut food = ItemStack::new(2, &Item::CARROT);
        assert!(!pig.interact(&bedrock, &mut food));
        assert_eq!(food.item_count, 2);
        assert!(!pig.is_in_love());
        assert!(pig.interact(&java, &mut food));
        assert_eq!(food.item_count, 1);
        assert!(!pig.interact(&java, &mut food));
        assert_eq!(food.item_count, 1);
        let mut saved = NbtCompound::new();
        pig.write_custom_nbt(&mut saved);
        assert_eq!(saved.get_int("InLove"), Some(81));
        assert_eq!(saved.get_uuid("LoveCause"), Some(java.gameprofile.id));

        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn feeding_piglets_respects_growth_lock_and_the_smallest_saved_age() -> std::io::Result<()>
    {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&root, "entity.pig,item.carrot").await;
        let pig = PigEntity::new(Entity::new(
            world.clone(),
            Vector3::new(11.0, 100.0, 10.5),
            &EntityType::PIG,
        ));
        let mut food = ItemStack::new(3, &Item::CARROT);
        pig.set_age(-24000);
        pig.set_age_locked(true);
        assert!(!pig.interact(&java, &mut food));
        assert_eq!(pig.get_age(), -24000);
        pig.set_age_locked(false);
        assert!(pig.interact(&bedrock, &mut food));
        assert_eq!(pig.get_age(), -21600);
        assert_eq!(food.item_count, 2);
        pig.set_age(i32::MIN);
        assert!(pig.interact(&java, &mut food));
        // Feed 10% of the remaining whole seconds without wrapping through zero.
        assert_eq!(pig.get_age(), i32::MIN + 214_748_360);
        assert_eq!(food.item_count, 1);
        assert!(!pig.is_in_love());

        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn farm_parents_keep_their_remaining_breeding_time_across_reload() -> std::io::Result<()>
    {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, [bedrock, java], client) =
            mixed_content_session(&root, "entity.pig,item.potato,item.beetroot").await;
        let make = || {
            PigEntity::new(Entity::new(
                world.clone(),
                Vector3::new(11.0, 100.0, 10.5),
                &EntityType::PIG,
            ))
        };
        let first = make();
        let other = make();
        let mut potatoes = ItemStack::new(2, &Item::POTATO);
        let mut beets = ItemStack::new(2, &Item::BEETROOT);
        java.gamemode.store(GameMode::Creative);
        assert!(first.interact(&bedrock, &mut potatoes));
        assert!(other.interact(&java, &mut beets));
        assert_eq!((potatoes.item_count, beets.item_count), (1, 2));
        BreedGoal::breed(first.as_ref(), other.as_ref(), None);
        let babies = world
            .get_entities_of_type_at_box(&first.get_entity().bounding_box.load(), |kind| {
                kind == &EntityType::PIG
            });
        assert_eq!(babies.len(), 1);
        let mut young = NbtCompound::new();
        babies[0].write_custom_nbt(&mut young);
        assert_eq!(
            young.get_int("Age"),
            Some(crate::entity::ageable::BABY_START_AGE)
        );

        for parent in [first, other] {
            assert!(!parent.is_breeding_ready());
            let mut saved = NbtCompound::new();
            parent.write_custom_nbt(&mut saved);
            assert_eq!(saved.get_int("Age"), Some(6000));
            let loaded = make();
            loaded.read_custom_nbt(&saved);
            assert!(!loaded.is_breeding_ready());
            assert!(!loaded.interact(&bedrock, &mut potatoes));
            assert_eq!(potatoes.item_count, 1);
            loaded.ageable_ai_step();
            let mut updated = NbtCompound::new();
            loaded.write_custom_nbt(&mut updated);
            assert_eq!(updated.get_int("Age"), Some(5999));

            updated.put_int("Age", 1);
            loaded.read_custom_nbt(&updated);
            assert!(!loaded.is_breeding_ready());
            loaded.ageable_ai_step();
            assert!(loaded.is_breeding_ready());
            assert!(loaded.interact(&java, &mut beets));
            assert_eq!(beets.item_count, 2);
        }

        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }
}
