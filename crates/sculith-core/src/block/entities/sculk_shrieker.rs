use super::{
    BlockEntity,
    vibration::{IncomingVibration, live_receiver},
};
use crate::block::blocks::sculk::sculk_shrieker::SculkShriekerBlock;
use crate::world::World;
use crate::world::game_event::{GameEventContext, GameEventListener, vibration_source_allowed};
use sculith_data::{
    BlockId, block_properties::SculkShriekerLikeProperties, game_event::GameEvent, tag,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use std::sync::{Arc, Mutex};

pub struct SculkShriekerBlockEntity {
    pub position: BlockPos,
    pub warning_level: Mutex<i32>,
    vibration: IncomingVibration,
}

impl GameEventListener for SculkShriekerBlockEntity {
    fn listener_position(&self) -> Vector3<f64> {
        self.position.to_centered_f64()
    }

    fn listener_radius(&self) -> i32 {
        Self::RADIUS
    }

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        origin: Vector3<f64>,
    ) -> bool {
        if !tag::GameEvent::MINECRAFT_SHRIEKER_CAN_LISTEN
            .0
            .contains(&event.name())
            || !vibration_source_allowed(event, context)
        {
            return false;
        }
        let Some(source) = context.source_entity else {
            return false;
        };
        let (block, state) = world.get_block_and_state_id(&self.position);
        if block.id != BlockId::SCULK_SHRIEKER
            || SculkShriekerLikeProperties::from_state_id(state).shrieking
            || SculkShriekerBlock::try_get_player(world, source).is_none()
        {
            return false;
        }
        self.vibration
            .offer(world, event, origin, self.position, Some(source))
    }
}

impl BlockEntity for SculkShriekerBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &sculith_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let warning_level = nbt.get_int("warning_level").unwrap_or(0);
        Self {
            position,
            warning_level: Mutex::new(warning_level),
            vibration: IncomingVibration::read_nbt(
                nbt,
                position,
                Self::RADIUS,
                tag::GameEvent::MINECRAFT_SHRIEKER_CAN_LISTEN.0,
            ),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.vibration.write_nbt(nbt);
        if let Ok(warning_level) = self.warning_level.lock() {
            nbt.put_int("warning_level", *warning_level);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        nbt.put_int("warning_level", *self.warning_level.try_lock().ok()?);
        Some(nbt)
    }

    fn tick(&self, world: &Arc<World>) {
        if let Some(signal) = self.vibration.tick(world, self.position)
            && live_receiver(world, self).is_some()
            && let Some(source) = signal.source(world)
            && let Some(player) = SculkShriekerBlock::try_get_player(world, source.as_ref())
        {
            SculkShriekerBlock::try_shriek(world, &self.position, &player);
        }
    }

    fn on_block_replaced_with_state(
        self: Arc<Self>,
        world: &Arc<World>,
        position: &BlockPos,
        previous: sculith_data::BlockStateId,
    ) {
        if previous.to_block_id() != BlockId::SCULK_SHRIEKER {
            return;
        }
        let props = SculkShriekerLikeProperties::from_state_id(previous);
        if props.shrieking && props.can_summon {
            let warning_level = *self
                .warning_level
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            SculkShriekerBlock::respond(world, position, warning_level);
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SculkShriekerBlockEntity {
    const RADIUS: i32 = 8;
    pub const ID: &'static str = "minecraft:sculk_shrieker";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            warning_level: Mutex::new(0),
            vibration: IncomingVibration::new(),
        }
    }
}
