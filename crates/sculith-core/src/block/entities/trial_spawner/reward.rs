use super::{BlockPos, EntityType, ItemStack, Vector3, World};
use crate::{
    entity::{Entity, item::ItemEntity},
    plugin::api::events::entity::item_spawn::ItemSpawnEvent,
};
use rand::RngExt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Prevent a second tick or key use while a hook runs. Readers (including
/// hooks inspecting block NBT) can still take a snapshot without waiting.
#[derive(Default)]
pub struct Operation(AtomicBool);
pub struct Guard<'a>(&'a AtomicBool);

impl Operation {
    pub(crate) fn enter(&self) -> Option<Guard<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Guard(&self.0))
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Both chambers use an upward dispense from above the block. Keep both
/// drop hooks and commit only if every stack in this payout is accepted.
pub fn eject(
    world: &Arc<World>,
    position: BlockPos,
    rewards: impl IntoIterator<Item = ItemStack>,
    commit: impl FnOnce() -> bool,
) -> bool {
    let origin = position.to_centered_f64().add(&Vector3::new(0.0, 0.7, 0.0));
    let mut drops = Vec::new();
    let server = world.server.upgrade();
    let mut rng = rand::rng();
    for stack in rewards {
        if stack.is_empty() || server.as_ref().is_some_and(|s| !s.content.item(stack.item)) {
            continue;
        }
        let entity = Entity::new(world.clone(), origin, &EntityType::ITEM);
        if let Some(server) = &server {
            let mut event =
                ItemSpawnEvent::new(entity.entity_id, origin, stack.item.registry_key.to_owned());
            server.plugin_manager.fire_blocking(server, &mut event);
            if event.cancelled {
                return false;
            }
        }
        let velocity = Vector3::new(
            rng.random_range(-0.035..0.035),
            rng.random_range(0.17..0.24),
            rng.random_range(-0.035..0.035),
        );
        drops.push(Arc::new(ItemEntity::new_with_velocity(
            entity, stack, velocity, 10,
        )));
    }
    if drops.is_empty() {
        return false;
    }
    world.spawn_item_batch(drops, commit)
}
