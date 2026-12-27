use super::World;
use crate::entity::{Entity, EntityBase, r#type::load_static_entity_from_nbt};
use sculith_data::{entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Only the ship marker has this attached block position and the elytra.
/// Ordinary template entities still get fresh UUIDs when placed.
fn ship_marker(record: &NbtCompound) -> Option<(BlockPos, i8)> {
    let item = record.get_compound("Item")?.get_string("id")?;
    if Item::from_registry_key(item)? != &Item::ELYTRA {
        return None;
    }
    let [x, y, z] = record.get_int_array("block_pos")? else {
        return None;
    };
    let block = BlockPos::new(*x, *y, *z);
    let facing = record.get_byte("Facing")?;
    (BlockPos::floored_v(Entity::saved_position(record)?) == block).then_some((block, facing))
}

fn occupied(world: &World, block: BlockPos, facing: i8, id: Uuid) -> bool {
    // Older worlds used random frame UUIDs. An existing, possibly empty frame
    // at the attachment point takes precedence over a retried structure pass.
    if let Some(chunk) = world.level.get_entity_chunk_sync(&block.chunk_position()) {
        let saved = chunk.data.lock().unwrap_or_else(PoisonError::into_inner);
        if saved.iter().any(|record| {
            record.get_uuid("UUID") == Some(id)
                || (record.get_string("id").and_then(EntityType::from_name)
                    == Some(&EntityType::ITEM_FRAME)
                    && record.get_byte("Facing") == Some(facing)
                    && Entity::saved_position(record).map(BlockPos::floored_v) == Some(block))
        }) {
            return true;
        }
    }
    world
        .get_entities_of_type_at_box(&BoundingBox::from_block(&block), |kind| {
            kind == &EntityType::ITEM_FRAME
        })
        .iter()
        .any(|frame| {
            let entity = frame.get_entity();
            !entity.is_removed()
                && entity.block_pos.load() == block
                && entity.data.load(Relaxed) == i32::from(facing)
        })
}

pub(super) fn spawn(world: &Arc<World>, mut record: NbtCompound) {
    if world
        .server
        .upgrade()
        .is_some_and(|server| !server.content.can_restore(&record))
    {
        return;
    }
    let Some((block, facing)) = ship_marker(&record) else {
        if let Some(frame) = load_static_entity_from_nbt(&record, Vector3::default(), world) {
            world.spawn_entity(frame);
        }
        return;
    };

    // The runtime World UUID changes across restarts. Use the persistent
    // world name, dimension, seed and attachment, never the template UUID.
    let key = format!(
        "sculith:end_ship:{}:{}:{}:{}:{}:{}:{facing}",
        world.get_world_name(),
        world.dimension.minecraft_name,
        world.level.seed.0,
        block.0.x,
        block.0.y,
        block.0.z,
    );
    let id = Uuid::new_v3(&Uuid::NAMESPACE_OID, key.as_bytes());
    let Some(pending) = world.reserve_entity_registration(id) else {
        return;
    };
    if occupied(world, block, facing, id) {
        return;
    }
    record.put_uuid("UUID", id);
    if let Some(frame) = load_static_entity_from_nbt(&record, Vector3::default(), world) {
        world.spawn_entity_with_init(
            frame,
            || {
                // Block recursive marker placement during the cancellable hook.
                // Normal publication obtains its own registration permit.
                let clear = !occupied(world, block, facing, id);
                drop(pending);
                clear
            },
            EntityBase::init_data_tracker,
        );
    }
}
