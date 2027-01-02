//! Values common to a group of command arrows before any actor is published.
use super::{
    Entity, breath, entity_data_flag, projectile::arrow::ArrowEntity,
    synched_entity_data::SynchedEntityData,
};
use sculith_nbt::compound::NbtCompound;
use std::collections::HashSet;

pub(crate) struct ArrowSpawnData {
    tags: HashSet<String>,
    no_gravity: bool,
    silent: bool,
    invulnerable: bool,
    on_ground: bool,
    air: i32,
}

impl ArrowSpawnData {
    pub(crate) fn read(nbt: &NbtCompound) -> Option<Self> {
        // Any other key can affect placement, owner, team, item or flight
        // state. Leave the entire compound to the normal entity loader.
        if !nbt.child_tags.keys().all(|key| {
            matches!(
                key.as_ref(),
                "Tags" | "NoGravity" | "Silent" | "Invulnerable" | "OnGround" | "Air"
            )
        }) {
            return None;
        }
        Some(Self {
            tags: Entity::scoreboard_tags_from_nbt(nbt),
            no_gravity: nbt.get_bool("NoGravity").unwrap_or(false),
            silent: nbt.get_bool("Silent").unwrap_or(false),
            invulnerable: nbt.get_bool("Invulnerable").unwrap_or(false),
            on_ground: nbt.get_bool("OnGround").unwrap_or(false),
            air: nbt
                .get_numeric_short("Air")
                .map_or(breath::MAX_AIR, i32::from),
        })
    }

    pub(crate) fn create(&self, mut base: Entity) -> ArrowEntity {
        // This base belongs exclusively to the fork. Seed the initial metadata
        // without looking up watchers or issuing live movement notifications.
        *base.air_supply.get_mut() = self.air;
        *base.silent.get_mut() = self.silent;
        *base.invulnerable.get_mut() = self.invulnerable;
        *base.on_ground.get_mut() = self.on_ground;
        *base.has_no_gravity.get_mut() = self.no_gravity;
        // Loading a compound defaults missing Fire to 0. A bare summon starts at -1.
        *base.fire_ticks.get_mut() = 0;
        if self.no_gravity {
            base.update_bedrock_base_flags(1i64 << entity_data_flag::HAS_GRAVITY, false);
        }
        base.scoreboard_tags
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .names
            .clone_from(&self.tags);
        base.synched_data = SynchedEntityData::arrow_base(self.air, self.silent, self.no_gravity);
        ArrowEntity::new(base, None)
    }
}
