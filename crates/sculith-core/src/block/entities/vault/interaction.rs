use super::{
    Arc, BlockEntity, BlockStateId, ItemStack, NbtCompound, NbtTag, VaultBlockEntity, World, reward,
};
use crate::{
    block::UseWithItemArgs,
    entity::EntityBase,
    world::loot::{LootContextParameters, generate_loot_from_handle},
};
use rand::seq::IndexedRandom;
use sculith_data::{
    Block,
    block_properties::{VaultLikeProperties, VaultState},
    item::Item,
    sound::{Sound, SoundCategory},
    world::WorldEvent,
};
use sculith_world::world::BlockFlags;

struct Config {
    key: Option<ItemStack>,
    loot: String,
    display: Option<String>,
    activation: f64,
    deactivation: f64,
}

fn item_tag(stack: &ItemStack) -> NbtCompound {
    let mut tag = NbtCompound::new();
    stack.write_item_stack(&mut tag);
    tag
}

fn next_item(data: &NbtCompound) -> Option<&NbtCompound> {
    data.get_list("items_to_eject")?.last()?.extract_compound()
}

impl VaultBlockEntity {
    const UNLOCK_DELAY: i64 = 14;
    const INTERVAL: i64 = 20;

    fn settings(&self, ominous: bool) -> Config {
        let config = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = config.as_ref();
        let (item, loot) = if ominous {
            (
                &Item::OMINOUS_TRIAL_KEY,
                "minecraft:chests/trial_chambers/reward_ominous",
            )
        } else {
            (&Item::TRIAL_KEY, "minecraft:chests/trial_chambers/reward")
        };
        let key = data.and_then(|cfg| cfg.get("key_item")).map_or_else(
            || Some(ItemStack::new(1, item)),
            |tag| {
                tag.extract_compound()
                    .and_then(ItemStack::read_item_stack)
                    .filter(|stack| !stack.is_empty())
            },
        );
        let range = |name| {
            data.and_then(|cfg| {
                cfg.get_double(name)
                    .or_else(|| cfg.get_float(name).map(f64::from))
                    .or_else(|| cfg.get_int(name).map(f64::from))
            })
            .filter(|n| n.is_finite() && *n >= 0.0)
        };
        let activation = range("activation_range").unwrap_or(4.0);
        Config {
            key,
            loot: data
                .and_then(|cfg| cfg.get_string("loot_table"))
                .unwrap_or(loot)
                .to_owned(),
            display: data
                .and_then(|cfg| cfg.get_string("override_loot_table_to_display"))
                .map(str::to_owned),
            activation,
            deactivation: range("deactivation_range").unwrap_or(4.5).max(activation),
        }
    }

    fn owner(&self, world: &World) -> Option<Arc<dyn BlockEntity>> {
        world.get_block_entity(&self.position).filter(|entity| {
            entity
                .as_any()
                .downcast_ref::<Self>()
                .is_some_and(|live| std::ptr::eq(live, self))
        })
    }

    fn set_state(
        &self,
        world: &Arc<World>,
        mut props: VaultLikeProperties,
        state: VaultState,
    ) -> bool {
        let old = props.to_state_id(&Block::VAULT);
        props.vault_state = state;
        world
            .set_block_state_if(
                &self.position,
                props.to_state_id(&Block::VAULT),
                BlockFlags::NOTIFY_ALL,
                |current| current == old,
            )
            .is_some()
            && self.owner(world).is_some()
    }

    fn connected(&self, world: &World, radius: f64) -> Vec<NbtTag> {
        let center = self.position.to_centered_f64();
        let rewarded = self
            .rewarded_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        world
            .players
            .load()
            .iter()
            .filter(|player| {
                !rewarded.contains(&player.gameprofile.id)
                    && !player.is_spectator()
                    && player.living_entity.is_alive()
                    && player
                        .get_entity()
                        .pos
                        .load()
                        .squared_distance_to_vec(&center)
                        <= radius * radius
            })
            .map(|player| NbtTag::uuid(player.gameprofile.id))
            .collect()
    }

    fn show(&self, world: &World, item: Option<NbtCompound>, viewers: Option<Vec<NbtTag>>) {
        {
            let mut shared = self
                .shared_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let data = shared.get_or_insert_default();
            if let Some(viewers) = viewers {
                data.put_list("connected_players", viewers);
            }
            if let Some(item) = item {
                data.put_compound("display_item", item);
            } else {
                data.child_tags.remove("display_item");
            }
        }
        if let Some(owner) = self.owner(world) {
            world.update_block_entity(&owner);
        }
    }

    fn sound(&self, world: &World, sound: Sound) {
        world.play_sound(
            sound,
            SoundCategory::Blocks,
            &self.position.to_centered_f64(),
        );
    }

    pub(crate) fn insert_key(&self, args: &mut UseWithItemArgs<'_>) {
        let Some(_operation) = self.operation.enter() else {
            return;
        };
        let world = args.world;
        let (block, state) = world.get_block_and_state_id(&self.position);
        if block != &Block::VAULT
            || self.owner(world).is_none()
            || args.player.is_spectator()
            || !args.player.living_entity.is_alive()
        {
            return;
        }
        let props = VaultLikeProperties::from_state_id(state);
        if props.vault_state != VaultState::Active {
            return;
        }
        let config = self.settings(props.ominous);
        let Some(key) = config.key else { return };
        if !args.server.content.item(key.item)
            || !args.item_stack.are_items_and_components_equal(&key)
            || args.item_stack.item_count < key.item_count
        {
            self.sound(world, Sound::BlockVaultInsertItemFail);
            return;
        }
        let player = args.player.gameprofile.id;
        if self.has_rewarded(&player) {
            self.sound(world, Sound::BlockVaultRejectRewardedPlayer);
            return;
        }
        let Some(table) = world.get_loot_table(&config.loot) else {
            return;
        };
        let params = LootContextParameters {
            world: Some(world),
            position: Some(self.position.to_centered_f64()),
            this_entity: Some(args.player.as_ref() as &dyn EntityBase),
            tool: Some(args.item_stack.clone()),
            ..Default::default()
        };
        let rewards: Vec<_> = generate_loot_from_handle(&table, rand::random(), &params)
            .into_iter()
            .filter(|stack| !stack.is_empty() && args.server.content.item(stack.item))
            .take(Self::MAX_ITEMS + 1)
            .map(|stack| NbtTag::Compound(item_tag(&stack)))
            .collect();
        if rewards.is_empty() || rewards.len() > Self::MAX_ITEMS {
            return;
        }
        if !self.set_state(world, props, VaultState::Unlocking) {
            return;
        }
        let resume = world.get_world_age().saturating_add(Self::UNLOCK_DELAY);
        let display = {
            let mut server = self
                .server_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let data = server.get_or_insert_default();
            if !self.record_claim(data, player) {
                return;
            }
            data.put_int("total_ejections_needed", rewards.len() as i32);
            data.put_list("items_to_eject", rewards);
            data.put_long("state_updating_resumes_at", resume);
            next_item(data).cloned()
        };
        args.item_stack
            .decrement_unless_creative(args.player.gamemode.load(), key.item_count);
        self.sound(world, Sound::BlockVaultInsertItem);
        self.show(
            world,
            display,
            Some(self.connected(world, config.deactivation)),
        );
    }

    pub(super) fn tick_vault(&self, world: &Arc<World>) {
        let now = world.get_world_age();
        let Some(_operation) = self.operation.enter() else {
            return;
        };
        let queued = {
            let mut server = self
                .server_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let data = server.get_or_insert_default();
            if data
                .get_long("state_updating_resumes_at")
                .is_some_and(|due| now < due)
            {
                return;
            }
            data.put_long(
                "state_updating_resumes_at",
                now.saturating_add(Self::INTERVAL),
            );
            next_item(data).cloned()
        };
        let (block, state) = world.get_block_and_state_id(&self.position);
        if block != &Block::VAULT || self.owner(world).is_none() {
            return;
        }
        let props = VaultLikeProperties::from_state_id(state);
        if let Some(next) = queued {
            if props.vault_state != VaultState::Ejecting {
                if self.set_state(world, props, VaultState::Ejecting) {
                    self.sound(world, Sound::BlockVaultOpenShutter);
                    self.show(world, Some(next), None);
                }
            } else if let Some(stack) = ItemStack::read_item_stack(&next) {
                self.eject_next(world, state, stack);
            }
            return;
        }
        self.update_viewers(world, props);
    }

    fn eject_next(&self, world: &Arc<World>, state: BlockStateId, stack: ItemStack) {
        let mut display = None;
        if !reward::eject(world, self.position, [stack], || {
            if self.owner(world).is_none() || world.get_block_state_id(&self.position) != state {
                return false;
            }
            let mut server = self
                .server_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let data = server.get_or_insert_default();
            let Some(NbtTag::List(queue)) = data.child_tags.get_mut("items_to_eject") else {
                return false;
            };
            if queue.pop().is_none() {
                return false;
            }
            display = next_item(data).cloned();
            true
        }) {
            return;
        }
        self.sound(world, Sound::BlockVaultEjectItem);
        world.sync_world_event(WorldEvent::AnimationVaultEjectItem, self.position, 0);
        self.show(world, display, None);
    }

    fn update_viewers(&self, world: &Arc<World>, props: VaultLikeProperties) {
        let config = self.settings(props.ominous);
        let range = if props.vault_state == VaultState::Inactive {
            config.activation
        } else {
            config.deactivation
        };
        let viewers = self.connected(world, range);
        let active = !viewers.is_empty();
        let next = if active {
            VaultState::Active
        } else {
            VaultState::Inactive
        };
        if props.vault_state != next {
            if !self.set_state(world, props, next) {
                return;
            }
            if props.vault_state == VaultState::Ejecting {
                self.sound(world, Sound::BlockVaultCloseShutter);
                self.server_data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_or_insert_default()
                    .put_int("total_ejections_needed", 0);
            }
            let event = if active {
                WorldEvent::AnimationVaultActivate
            } else {
                WorldEvent::AnimationVaultDeactivate
            };
            world.sync_world_event(event, self.position, i32::from(props.ominous));
        } else if !active {
            return;
        }
        let display = if active
            && let Some(table) =
                world.get_loot_table(config.display.as_deref().unwrap_or(&config.loot))
        {
            let params = LootContextParameters {
                world: Some(world),
                position: Some(self.position.to_centered_f64()),
                ..Default::default()
            };
            let mut items = generate_loot_from_handle(&table, rand::random(), &params);
            let server = world.server.upgrade();
            items.retain(|item| {
                !item.is_empty() && server.as_ref().is_none_or(|s| s.content.item(item.item))
            });
            items.choose(&mut rand::rng()).map(item_tag)
        } else {
            None
        };
        self.show(world, display, Some(viewers));
    }
}
