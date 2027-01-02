use std::sync::Arc;

use sculith_data::entity::EntityStatus;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_util::arc_cell::ArcCell;

use crate::{block::entities::mob_spawner::MobileSpawner, entity::Entity};

pub(super) struct SpawnerMinecart {
    state: ArcCell<MobileSpawner>,
}

impl SpawnerMinecart {
    pub(super) fn new() -> Self {
        Self {
            state: ArcCell::from_pointee(MobileSpawner::new((), None)),
        }
    }

    pub(super) fn tick(&self, entity: &Entity) {
        let world = entity.world.load_full();
        // Spawner callbacks can replace the cart's data. Release the cell
        // guard before callbacks and discard work from a superseded cycle.
        let state = self.state.load_full();
        state.tick_at(
            &world,
            entity.block_pos.load(),
            || Arc::ptr_eq(&state, &self.state.load_full()),
            || {},
            || world.broadcast_entity_event(entity, EntityStatus::Jump, ActorEventID::None),
        );
    }

    pub(super) fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.state.load().write_spawner_nbt(nbt);
    }

    pub(super) fn read_nbt(&self, nbt: &NbtCompound) {
        self.state
            .store(Arc::new(MobileSpawner::from_data(nbt, ())));
    }
}
