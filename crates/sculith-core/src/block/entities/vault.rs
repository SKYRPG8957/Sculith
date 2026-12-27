use super::{
    BlockEntity,
    bedrock::{BedrockBlockActorBuilder, bedrock_item_name},
    trial_spawner::reward,
};
use crate::world::World;
use rustc_hash::FxHashSet;
use sculith_data::{BlockStateId, item_stack::ItemStack};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

mod interaction;

pub struct VaultBlockEntity {
    pub position: BlockPos,
    pub config: Mutex<Option<NbtCompound>>,
    pub server_data: Mutex<Option<NbtCompound>>,
    pub shared_data: Mutex<Option<NbtCompound>>,
    pub rewarded_players: Mutex<FxHashSet<Uuid>>,
    operation: reward::Operation,
}

impl BlockEntity for VaultBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }
    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        let mut server = nbt.get_compound("server_data").cloned();
        let mut players = FxHashSet::default();
        if let Some(data) = &mut server {
            // The UUID list is insertion ordered on disk. Only the newest 128
            // distinct claims count, even when loading an edited save.
            let mut history: Vec<_> = data
                .get_list("rewarded_players")
                .unwrap_or_default()
                .iter()
                .rev()
                .filter_map(|entry| match entry {
                    NbtTag::String(id) => Uuid::parse_str(id).ok(),
                    _ => entry.extract_uuid(),
                })
                .filter(|id| players.insert(*id))
                .take(Self::MAX_PLAYERS)
                .map(NbtTag::uuid)
                .collect();
            history.reverse();
            data.put_list("rewarded_players", history);
            if let Some(NbtTag::List(queue)) = data.child_tags.get_mut("items_to_eject") {
                queue.truncate(Self::MAX_ITEMS);
                queue.retain(|entry| {
                    entry
                        .extract_compound()
                        .and_then(ItemStack::read_item_stack)
                        .is_some_and(|item| !item.is_empty())
                });
            }
        }
        Self {
            position,
            config: Mutex::new(nbt.get_compound("config").cloned()),
            server_data: Mutex::new(server),
            shared_data: Mutex::new(nbt.get_compound("shared_data").cloned()),
            rewarded_players: Mutex::new(players),
            operation: reward::Operation::default(),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        for (key, field) in [
            ("config", &self.config),
            ("server_data", &self.server_data),
            ("shared_data", &self.shared_data),
        ] {
            if let Some(data) = field
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                nbt.put_compound(key, data.clone());
            }
        }
    }

    fn tick(&self, world: &Arc<World>) {
        self.tick_vault(world);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Some(shared) = self.shared_data.try_lock().ok()?.as_ref() {
            nbt.put_compound("shared_data", shared.clone());
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(&self, _state_id: BlockStateId) -> Option<NbtCompound> {
        let mut data = NbtCompound::new();
        if let Some(stack) = self
            .shared_data
            .try_lock()
            .ok()?
            .as_ref()
            .and_then(|shared| shared.get_compound("display_item"))
            .and_then(ItemStack::read_item_stack)
        {
            let mut item = NbtCompound::new();
            item.put_string("Name", bedrock_item_name(stack.item.registry_key));
            item.put_byte("Count", stack.item_count as i8);
            item.put_short("Damage", 0);
            data.put_compound("display_item", item);
        }
        Some(
            BedrockBlockActorBuilder::new("Vault", self.position)
                .movable(false)
                .put_compound("shared_data", data)
                .finish(),
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl VaultBlockEntity {
    pub const ID: &'static str = "minecraft:vault";
    const MAX_PLAYERS: usize = 128;
    const MAX_ITEMS: usize = 256;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self::from_nbt(&NbtCompound::new(), position)
    }

    pub fn has_rewarded(&self, player_id: &Uuid) -> bool {
        self.rewarded_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(player_id)
    }

    pub fn mark_rewarded(&self, player_id: Uuid) {
        let mut server = self
            .server_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.record_claim(server.get_or_insert_default(), player_id);
    }

    fn record_claim(&self, data: &mut NbtCompound, player: Uuid) -> bool {
        let mut players = self
            .rewarded_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !players.insert(player) {
            return false;
        }
        let mut history = match data.child_tags.remove("rewarded_players") {
            Some(NbtTag::List(history)) => history,
            _ => Vec::new(),
        };
        if history.len() == Self::MAX_PLAYERS
            && let Some(old) = history.remove(0).extract_uuid()
        {
            players.remove(&old);
        }
        history.push(NbtTag::uuid(player));
        data.put_list("rewarded_players", history);
        true
    }
}
