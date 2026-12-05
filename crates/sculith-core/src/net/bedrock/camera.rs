use sculith_protocol::bedrock::client::CCameraInstruction;
use std::sync::atomic::Ordering;

use crate::{
    entity::{Entity, EntityBase, player::Player},
    world::World,
};

use super::BedrockClient;

impl BedrockClient {
    pub(crate) fn attach_camera(&self, player: &Player, actor: &Entity) -> bool {
        self.update_camera(
            player,
            Some(actor),
            &CCameraInstruction::attach_to_entity(i64::from(actor.entity_id)),
        )
    }

    pub(crate) fn detach_camera(&self, player: &Player) -> bool {
        self.update_camera(player, None, &CCameraInstruction::detach_from_entity())
    }

    pub(crate) fn clear_camera(&self, player: &Player) -> bool {
        self.update_camera(player, None, &CCameraInstruction::clear())
    }

    fn update_camera(
        &self,
        player: &Player,
        actor: Option<&Entity>,
        instruction: &CCameraInstruction,
    ) -> bool {
        let world = player.world();
        if !self.is_current_protocol() || !self.camera_player_is_ready(player, &world) {
            return false;
        }
        let epoch = self.world_input_epoch();
        let Ok(frame) = self.serialize_packet(instruction) else {
            return false;
        };
        // Observers can move the player or remove the actor. Run them before acquiring
        // either lock and only commit a camera instruction that matches the state we track.
        let (translated, extras) = self.translate_outgoing(frame.clone(), true);
        let retained = translated.as_ref() == Some(&frame);
        let follows_self = actor.is_some_and(|actor| std::ptr::eq(actor, player.get_entity()));

        let queue = || {
            let mut attachment = self
                .activity
                .camera_attachment
                .get_or_init(std::sync::Mutex::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.world_input_epoch() != epoch
                || !self.camera_player_is_ready(player, &world)
                || (follows_self && player.living_entity.is_dead_or_dying())
                || actor.is_some_and(|actor| {
                    actor.is_removed() || !std::ptr::eq(actor.world.load().as_ref(), world.as_ref())
                })
            {
                return false;
            }
            if !retained {
                self.queue_extra_packets(extras);
                return false;
            }
            if !self.queue_translated_packet(frame, extras) {
                return false;
            }
            *attachment = actor.map(|actor| actor.entity_id);
            true
        };
        if let Some(actor) = actor.filter(|_| !follows_self) {
            world
                .entity_tracker
                .get_tracked_entity(actor.entity_id)
                .is_some_and(|tracked| tracked.with_bedrock_camera_viewer(player, actor, queue))
        } else {
            queue()
        }
    }

    fn camera_player_is_ready(&self, player: &Player, world: &World) -> bool {
        player.has_stable_world_membership()
            && player.bedrock_spawned.load(Ordering::Acquire)
            && player.has_client_loaded()
            && player.can_simulate_in(world)
            && self
                .player
                .load()
                .as_deref()
                .is_some_and(|current| std::ptr::eq(current, player))
    }

    pub(crate) fn retire_camera_attachment(&self, actor_id: Option<i32>) {
        let Some(state) = self.activity.camera_attachment.get() else {
            return;
        };
        let mut attachment = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if attachment.is_some_and(|attached| actor_id.is_none_or(|actor| actor == attached)) {
            // Lifecycle cleanup cannot re-enter plugins while a transfer or pairing is held.
            if let Ok(frame) = self.serialize_packet(&CCameraInstruction::detach_from_entity()) {
                self.queue_translated_packet(frame, Vec::new());
            }
            *attachment = None;
        }
    }

    pub(super) fn forget_camera_attachment(&self) {
        if let Some(state) = self.activity.camera_attachment.get() {
            *state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }
}
