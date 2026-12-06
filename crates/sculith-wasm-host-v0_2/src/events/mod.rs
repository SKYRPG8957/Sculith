use std::{any::Any, mem::Discriminant, sync::Arc};

use sculith_data::{Block, entity::EntityType};
use sculith_inventory::screen_handler::ClickType;
use sculith_protocol::java::server::play::ActionType;
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use wasmtime::component::Resource;

use crate::sculith;
use sculith_core::{
    entity::player::Player,
    plugin::{BoxFuture, EventHandler, Payload},
    server::Server,
    world::World,
};
use sculith_wasm_host_common::{plugin::WasmPlugin, state::PluginHostState};

pub mod block;
pub mod cleanup;
pub mod dialog;
pub mod enchantment;
pub mod entity;
pub mod hanging;
pub mod inventory;
pub mod player;
pub mod raid;
pub mod server;
pub mod vehicle;
pub mod world;

pub use cleanup::*;

impl sculith::plugin::event::Host for PluginHostState {}

pub struct WasmPluginEventHandler {
    pub handler_id: u32,
    pub plugin: Arc<WasmPlugin>,
}

pub trait ToFromWasmEvent {
    fn to_wasm_event(&self, state: &mut PluginHostState) -> crate::sculith::plugin::event::Event;

    fn from_wasm_event(
        event: crate::sculith::plugin::event::Event,
        state: &mut PluginHostState,
    ) -> Self;

    fn apply_wasm_event(
        &mut self,
        event: crate::sculith::plugin::event::Event,
        state: &mut PluginHostState,
    ) where
        Self: Sized,
    {
        *self = Self::from_wasm_event(event, state);
    }
}

pub(super) const fn to_wasm_position(position: Vector3<f64>) -> sculith::plugin::common::Position {
    (position.x, position.y, position.z)
}

pub(super) const fn from_wasm_position(
    position: sculith::plugin::common::Position,
) -> Vector3<f64> {
    Vector3::new(position.0, position.1, position.2)
}

pub(super) const fn to_wasm_block_position(
    position: BlockPos,
) -> sculith::plugin::common::BlockPos {
    sculith::plugin::common::BlockPos {
        x: position.0.x,
        y: position.0.y,
        z: position.0.z,
    }
}

pub(super) const fn from_wasm_block_position(
    position: sculith::plugin::common::BlockPos,
) -> BlockPos {
    BlockPos::new(position.x, position.y, position.z)
}

pub(super) fn to_wasm_block_name(block: &'static Block) -> String {
    format!("minecraft:{}", block.name)
}

pub(super) fn from_wasm_block_name(block_name: &str) -> &'static Block {
    Block::from_registry_key(block_name.strip_prefix("minecraft:").unwrap_or(block_name))
        .unwrap_or(&Block::AIR)
}

pub(super) fn to_wasm_entity_type(entity_type: &'static EntityType) -> String {
    format!("minecraft:{}", entity_type.resource_name)
}

pub(super) fn from_wasm_entity_type(entity_type: &str) -> &'static EntityType {
    EntityType::from_name(
        entity_type
            .strip_prefix("minecraft:")
            .unwrap_or(entity_type),
    )
    .unwrap_or(&EntityType::PLAYER)
}

pub(super) const fn to_wasm_hand(hand: Hand) -> sculith::plugin::common::Hand {
    match hand {
        Hand::Left => sculith::plugin::common::Hand::Left,
        Hand::Right => sculith::plugin::common::Hand::Right,
    }
}

pub(super) const fn from_wasm_hand(hand: sculith::plugin::common::Hand) -> Hand {
    match hand {
        sculith::plugin::common::Hand::Left => Hand::Left,
        sculith::plugin::common::Hand::Right => Hand::Right,
    }
}

pub(super) const fn to_wasm_entity_interaction_action(
    action: ActionType,
) -> sculith::plugin::event::EntityInteractionAction {
    match action {
        ActionType::Interact => sculith::plugin::event::EntityInteractionAction::Interact,
        ActionType::Attack => sculith::plugin::event::EntityInteractionAction::Attack,
        ActionType::InteractAt => sculith::plugin::event::EntityInteractionAction::InteractAt,
    }
}

pub(super) const fn from_wasm_entity_interaction_action(
    action: sculith::plugin::event::EntityInteractionAction,
) -> ActionType {
    match action {
        sculith::plugin::event::EntityInteractionAction::Interact => ActionType::Interact,
        sculith::plugin::event::EntityInteractionAction::Attack => ActionType::Attack,
        sculith::plugin::event::EntityInteractionAction::InteractAt => ActionType::InteractAt,
    }
}

pub(super) const fn to_wasm_game_mode(game_mode: GameMode) -> sculith::plugin::common::GameMode {
    match game_mode {
        GameMode::Survival => sculith::plugin::common::GameMode::Survival,
        GameMode::Creative => sculith::plugin::common::GameMode::Creative,
        GameMode::Adventure => sculith::plugin::common::GameMode::Adventure,
        GameMode::Spectator => sculith::plugin::common::GameMode::Spectator,
    }
}

pub(super) const fn from_wasm_game_mode(game_mode: sculith::plugin::common::GameMode) -> GameMode {
    match game_mode {
        sculith::plugin::common::GameMode::Survival => GameMode::Survival,
        sculith::plugin::common::GameMode::Creative => GameMode::Creative,
        sculith::plugin::common::GameMode::Adventure => GameMode::Adventure,
        sculith::plugin::common::GameMode::Spectator => GameMode::Spectator,
    }
}

pub(super) const fn to_wasm_click_type(click_type: ClickType) -> sculith::plugin::gui::ClickType {
    match click_type {
        ClickType::Left => sculith::plugin::gui::ClickType::Left,
        ClickType::Right => sculith::plugin::gui::ClickType::Right,
        ClickType::ShiftLeft => sculith::plugin::gui::ClickType::ShiftLeft,
        ClickType::ShiftRight => sculith::plugin::gui::ClickType::ShiftRight,
        ClickType::Middle => sculith::plugin::gui::ClickType::Middle,
        ClickType::Drop => sculith::plugin::gui::ClickType::Drop,
        ClickType::ControlDrop => sculith::plugin::gui::ClickType::ControlDrop,
        ClickType::DoubleClick => sculith::plugin::gui::ClickType::DoubleClick,
        ClickType::NumberKey(_) => sculith::plugin::gui::ClickType::NumberKey,
        ClickType::Unknown => sculith::plugin::gui::ClickType::Unknown,
    }
}

pub(super) const fn from_wasm_click_type(click_type: sculith::plugin::gui::ClickType) -> ClickType {
    match click_type {
        sculith::plugin::gui::ClickType::Left => ClickType::Left,
        sculith::plugin::gui::ClickType::Right => ClickType::Right,
        sculith::plugin::gui::ClickType::ShiftLeft => ClickType::ShiftLeft,
        sculith::plugin::gui::ClickType::ShiftRight => ClickType::ShiftRight,
        sculith::plugin::gui::ClickType::Middle => ClickType::Middle,
        sculith::plugin::gui::ClickType::Drop => ClickType::Drop,
        sculith::plugin::gui::ClickType::ControlDrop => ClickType::ControlDrop,
        sculith::plugin::gui::ClickType::DoubleClick => ClickType::DoubleClick,
        sculith::plugin::gui::ClickType::NumberKey => ClickType::NumberKey(0), // Default to 0
        sculith::plugin::gui::ClickType::Unknown => ClickType::Unknown,
    }
}

pub(super) fn consume_player(
    state: &mut PluginHostState,
    player: &Resource<sculith::plugin::player::Player>,
) -> Arc<Player> {
    state
        .resource_table
        .delete::<Arc<Player>>(Resource::new_own(player.rep()))
        .expect("invalid player resource handle")
}

pub(super) fn consume_text_component(
    state: &mut PluginHostState,
    text_component: &Resource<sculith::plugin::text::TextComponent>,
) -> sculith_util::text::TextComponent {
    state
        .resource_table
        .delete::<sculith_util::text::TextComponent>(Resource::new_own(text_component.rep()))
        .expect("invalid text-component resource handle")
}

pub(super) fn consume_world(
    state: &mut PluginHostState,
    world: &Resource<sculith::plugin::world::World>,
) -> Arc<World> {
    state
        .resource_table
        .delete::<Arc<World>>(Resource::new_own(world.rep()))
        .expect("invalid world resource handle")
}

type WasmEvent = crate::sculith::plugin::event::Event;

/// An event crossing into a guest handler and back
trait PendingWasmEvent: Send {
    fn to_wasm(&self, state: &mut PluginHostState) -> WasmEvent;

    fn from_wasm(
        self: Box<Self>,
        returned_event: WasmEvent,
        dispatched_case: Discriminant<WasmEvent>,
        state: &mut PluginHostState,
    ) -> wasmtime::Result<Box<dyn Any + Send>>;
}

struct NotifiedEvent<E>(E);

impl<E: ToFromWasmEvent + Send> PendingWasmEvent for NotifiedEvent<E> {
    fn to_wasm(&self, state: &mut PluginHostState) -> WasmEvent {
        self.0.to_wasm_event(state)
    }

    fn from_wasm(
        self: Box<Self>,
        returned_event: WasmEvent,
        _dispatched_case: Discriminant<WasmEvent>,
        state: &mut PluginHostState,
    ) -> wasmtime::Result<Box<dyn Any + Send>> {
        cleanup_event(&returned_event, state);
        Ok(Box::new(()))
    }
}

struct BlockingEvent<E>(E);

impl<E: ToFromWasmEvent + Send + 'static> PendingWasmEvent for BlockingEvent<E> {
    fn to_wasm(&self, state: &mut PluginHostState) -> WasmEvent {
        self.0.to_wasm_event(state)
    }

    fn from_wasm(
        self: Box<Self>,
        returned_event: WasmEvent,
        dispatched_case: Discriminant<WasmEvent>,
        state: &mut PluginHostState,
    ) -> wasmtime::Result<Box<dyn Any + Send>> {
        if std::mem::discriminant(&returned_event) != dispatched_case {
            cleanup_event(&returned_event, state);
            return Err(wasmtime::Error::msg(
                "Returned event variant does not match the dispatched event",
            ));
        }
        let mut updated_event = self.0;
        updated_event.apply_wasm_event(returned_event, state);
        Ok(Box::new(updated_event))
    }
}

impl WasmPluginEventHandler {
    // Kept non-generic over the event type so the guest round trip is compiled once
    async fn dispatch(
        &self,
        server: Arc<Server>,
        event: Box<dyn PendingWasmEvent>,
    ) -> wasmtime::Result<Box<dyn Any + Send>> {
        let handler_id = self.handler_id;
        let function = self.plugin.instance::<crate::Plugin>().func_handle_event();
        self.plugin
            .store
            .call_guest(move |mut guest| {
                Box::pin(async move {
                    let (wasm_event, server_res) = guest.with(|mut store| {
                        let wasm_event = event.to_wasm(store.data_mut());
                        match store.data_mut().add(server) {
                            Ok(resource) => Ok((wasm_event, resource)),
                            Err(error) => {
                                cleanup_event(&wasm_event, store.data_mut());
                                Err(error)
                            }
                        }
                    })?;
                    let dispatched_case = std::mem::discriminant(&wasm_event);
                    // The guest owns the input resources once lowered
                    // Only a successful return transfers the returned event's resources back to the host
                    let (returned_event,) = guest
                        .call(function, (handler_id, server_res, wasm_event))
                        .await?;
                    guest.with(|mut store| {
                        event.from_wasm(returned_event, dispatched_case, store.data_mut())
                    })
                })
            })
            .await
    }
}

impl<E: Payload + ToFromWasmEvent + Clone + 'static> EventHandler<E> for WasmPluginEventHandler {
    fn handle<'a>(&'a self, server: &'a Arc<Server>, event: &'a E) -> BoxFuture<'a, ()> {
        Box::pin(async {
            let pending = Box::new(NotifiedEvent(event.clone()));
            if let Err(error) = self.dispatch(server.clone(), pending).await {
                tracing::error!(handler_id = self.handler_id, %error, "Wasm event handler failed");
            }
        })
    }

    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut E,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {
            let pending = Box::new(BlockingEvent(event.clone()));
            match self.dispatch(server.clone(), pending).await {
                Ok(updated_event) => {
                    if let Ok(updated_event) = updated_event.downcast::<E>() {
                        *event = *updated_event;
                    }
                }
                Err(error) => {
                    tracing::error!(
                        handler_id = self.handler_id,
                        %error,
                        "Blocking Wasm event handler failed"
                    );
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_core::plugin::block::block_from_to::BlockFromToEvent;
    use sculith_core::plugin::server::{
        server_broadcast::ServerBroadcastEvent, server_command::ServerCommandEvent,
    };
    use sculith_util::text::TextComponent;

    #[test]
    fn blocking_fluid_flow_keeps_native_block_after_guest_edits() -> wasmtime::Result<()> {
        let mut state = PluginHostState::new();
        let original = BlockFromToEvent::new(
            BlockPos::new(-1, 64, 8),
            BlockPos::new(0, 64, 8),
            &Block::LAVA,
        );
        let pending: Box<dyn PendingWasmEvent> = Box::new(BlockingEvent(original));
        let mut returned = pending.to_wasm(&mut state);
        let dispatched_case = std::mem::discriminant(&returned);
        let WasmEvent::BlockFromToEvent(data) = &mut returned else {
            return Err(wasmtime::Error::msg("Expected a Wasm fluid flow event"));
        };
        assert_eq!(
            (data.from_pos.x, data.from_pos.y, data.from_pos.z),
            (-1, 64, 8)
        );
        assert_eq!((data.to_pos.x, data.to_pos.y, data.to_pos.z), (0, 64, 8));
        assert!(!data.cancelled);

        data.from_pos = sculith::plugin::common::BlockPos {
            x: -17,
            y: 63,
            z: -4,
        };
        data.to_pos = sculith::plugin::common::BlockPos {
            x: -16,
            y: 62,
            z: -3,
        };
        data.cancelled = true;

        let updated = pending
            .from_wasm(returned, dispatched_case, &mut state)?
            .downcast::<BlockFromToEvent>()
            .map_err(|_| wasmtime::Error::msg("Expected a native fluid flow event"))?;
        assert_eq!(updated.from_pos, BlockPos::new(-17, 63, -4));
        assert_eq!(updated.to_pos, BlockPos::new(-16, 62, -3));
        assert!(updated.cancelled);
        assert_eq!(updated.block.id, Block::LAVA.id);
        Ok(())
    }

    #[test]
    fn blocking_event_validates_returned_case_and_releases_rejected_resources() {
        let mut state = PluginHostState::new();
        let original = ServerCommandEvent::new("say original".to_string());
        let pending: Box<dyn PendingWasmEvent> = Box::new(BlockingEvent(original.clone()));
        let dispatched_case = std::mem::discriminant(&pending.to_wasm(&mut state));
        let broadcast = ServerBroadcastEvent::new(
            TextComponent::text("unexpected"),
            TextComponent::text("sender"),
        );
        let returned = broadcast.to_wasm_event(&mut state);
        let WasmEvent::ServerBroadcastEvent(data) = &returned else {
            panic!("expected broadcast event");
        };
        let rejected_handles = [data.message.rep(), data.sender.rep()];
        let retained_text: Resource<sculith::plugin::text::TextComponent> = state
            .add(TextComponent::text("retained"))
            .expect("insert unrelated resource");

        let result = pending.from_wasm(returned, dispatched_case, &mut state);
        assert_eq!(
            result.expect_err("reject mismatched case").to_string(),
            "Returned event variant does not match the dispatched event"
        );
        for rep in rejected_handles {
            assert!(
                state
                    .resource_table
                    .get::<TextComponent>(&Resource::new_borrow(rep))
                    .is_err()
            );
        }
        assert!(state.get(&retained_text).is_ok());

        let pending: Box<dyn PendingWasmEvent> = Box::new(BlockingEvent(original));
        let mut returned = pending.to_wasm(&mut state);
        if let WasmEvent::ServerCommandEvent(data) = &mut returned {
            data.command = "say updated".to_string();
            data.cancelled = true;
        }
        let updated = pending
            .from_wasm(returned, dispatched_case, &mut state)
            .expect("accept matching case")
            .downcast::<ServerCommandEvent>()
            .expect("return command event");
        assert_eq!(updated.command, "say updated");
        assert!(updated.cancelled);
    }
}
