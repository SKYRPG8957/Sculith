use super::{SpawnData, TrialSpawner, TrialSpawnerBlockEntity};
use crate::{
    block::entities::bedrock::{BedrockBlockActorBuilder, bedrock_item_name},
    entity::entity_type_to_bedrock_identifier,
    world::World,
};
use sculith_data::entity::EntityType;
use sculith_nbt::compound::NbtCompound;

impl TrialSpawner {
    /// Select once on activation. The server must spawn the mob shown while
    /// waiting, including its equipment, size and baby variant after reload.
    pub(super) fn prepare_preview(&mut self, world: &World) -> bool {
        if self.data.next_spawn_data.is_none() {
            self.data.next_spawn_data = self.active_config().pick_for_world(world);
        }
        self.data
            .next_spawn_data
            .as_ref()
            .and_then(|spawn| spawn.entity_type)
            .is_some_and(|kind| world.allows_entity(kind))
    }
}

impl TrialSpawnerBlockEntity {
    /// Keep variant fields used by the spinning mob. Equipment tables,
    /// spawn rules, passengers and entity UUIDs are server data.
    pub(super) fn display_spawn(kind: &EntityType, raw: Option<&NbtCompound>) -> NbtCompound {
        let mut entity = NbtCompound::new();
        entity.put_string("id", format!("minecraft:{}", kind.resource_name));
        if let Some(baby) = raw.and_then(|tag| tag.get_bool("IsBaby")) {
            entity.put_bool("IsBaby", baby);
        }
        if let Some(size) = raw.and_then(|tag| {
            tag.get_int("Size")
                .or_else(|| tag.get_byte("Size").map(i32::from))
        }) {
            entity.put_int("Size", size.clamp(0, 126));
        }
        let mut spawn = NbtCompound::new();
        spawn.put_compound("entity", entity);
        spawn
    }

    pub(crate) fn public_nbt(
        saved: &NbtCompound,
        content: Option<&crate::content::Content>,
    ) -> NbtCompound {
        let state = saved.get_compound("spawner_data").unwrap_or(saved);
        let mut data = NbtCompound::new();
        if let Some(time) = state
            .get_long("next_mob_spawns_at")
            .or_else(|| state.get_int("next_mob_spawns_at").map(i64::from))
        {
            data.put_long("next_mob_spawns_at", time);
        }
        if let Some(content) = content
            && let Some(actor) = state
                .get_compound("spawn_data")
                .and_then(|spawn| spawn.get_compound("entity"))
            && let Some(id) = actor.get_string("id")
            && let Some(kind) = EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
            && content.entity(kind)
        {
            data.put_compound("spawn_data", Self::display_spawn(kind, Some(actor)));
        }
        data
    }

    pub(super) fn visible_type(&self, spawn: &SpawnData) -> Option<&'static EntityType> {
        let kind = spawn.entity_type?;
        if let Some(handle) = self.world.get()
            && !handle.upgrade()?.allows_entity(kind)
        {
            return None;
        }
        Some(kind)
    }

    pub(super) fn bedrock_preview(&self) -> Option<NbtCompound> {
        let mut actor = BedrockBlockActorBuilder::new("TrialSpawner", self.position).movable(false);
        let trial = self.trial_spawner.try_lock().ok()?;
        if let Some(kind) = trial
            .data
            .next_spawn_data
            .as_ref()
            .and_then(|spawn| self.visible_type(spawn))
        {
            let mut spawn = NbtCompound::new();
            spawn.put_string(
                "TypeId",
                bedrock_item_name(entity_type_to_bedrock_identifier(kind)),
            );
            // Bedrock displays a single selected actor. Its weight is not Java's slime size.
            spawn.put_int("Weight", 1);
            actor = actor.put_compound("spawn_data", spawn);
        }
        Some(actor.finish())
    }
}
