//! Player pushes are emitted in player order after the entity pass. The
//! audience of each push can differ even inside one chunk. Keep a selection
//! per connection and flush it before that connection's own impulse.

use super::{
    BedrockConnectionPacketSentEvent, Bytes, CEntityVelocity, CSetActorMotion, ClientPlatform,
    Entity, EntityBase, FxHashMap, JavaByVersion, MIN_INDEXED_PLAYER_VIEWS, PacketSentEvent,
    Player, Relaxed, Server, SharedJavaPackets, World,
};
use crate::net::{PacketObserverHint, bedrock::OutgoingPacket};
use std::cell::OnceCell;
use std::sync::Arc;

const MIN_CHANGED: usize = 8;
const SOURCES: usize = u64::BITS as usize;
// A viewer can disconnect or change worlds during the pass. Limit the number
// of distinct retained connections independently of the source count.
const MAX_RECIPIENTS: usize = 512;

struct Motion {
    java: CEntityVelocity,
    bedrock: CSetActorMotion,
    java_frames: JavaByVersion<OnceCell<Option<Bytes>>>,
    bedrock_frame: OnceCell<Option<Bytes>>,
}

impl Motion {
    fn frame(&self, viewer: &ClientPlatform) -> Option<Bytes> {
        match viewer {
            ClientPlatform::Java(client) => {
                let version = client.version.load().native_codec();
                self.java_frames
                    .get(version)
                    .get_or_init(|| World::encode_broadcast(&self.java, version))
                    .clone()
            }
            ClientPlatform::Bedrock(client) => self
                .bedrock_frame
                .get_or_init(|| match client.serialize_packet(&self.bedrock) {
                    Ok(frame) => Some(frame),
                    Err(error) => {
                        tracing::error!(%error, "Could not encode a Bedrock watcher velocity");
                        None
                    }
                })
                .clone(),
        }
    }
}

struct Audience {
    client: Arc<ClientPlatform>,
    mask: u64,
}

impl Audience {
    fn send(
        &mut self,
        motions: &[Motion],
        observers: Option<&PacketObserverHint<'_>>,
        scratch: &mut Vec<OutgoingPacket>,
    ) {
        if self.mask == 0 {
            return;
        }
        let mut mask = std::mem::take(&mut self.mask);
        let frames = std::iter::from_fn(|| {
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if let Some(data) = motions[i].frame(&self.client) {
                    return Some(data);
                }
            }
            None
        });
        match self.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packets = SharedJavaPackets::from(frames.collect::<Vec<_>>());
                client.try_enqueue_shared_with_observer_hint(&packets, observers);
            }
            ClientPlatform::Bedrock(client) => {
                client.enqueue_watcher_velocities(frames, observers, scratch);
            }
        }
    }
}

pub struct PlayerVelocities<'a> {
    world: &'a World,
    observers: Option<PacketObserverHint<'a>>,
    motions: Vec<Motion>,
    viewers: FxHashMap<usize, Audience>,
    scratch: Vec<OutgoingPacket>,
}

impl<'a> PlayerVelocities<'a> {
    pub(in crate::world) fn dispatch(world: &'a World, server: &Server, players: &[Arc<Player>]) {
        // Avoid allocating a table for quiet ticks. These relaxed reads select
        // only a delivery strategy. Player still claims the real flags once.
        if !std::ptr::eq(world.server.as_ptr(), server)
            || players.len() < MIN_INDEXED_PLAYER_VIEWS
            || players
                .iter()
                .filter(|p| p.get_entity().velocity_dirty.load(Relaxed))
                .take(MIN_CHANGED)
                .count()
                < MIN_CHANGED
            || server.plugin_manager.try_without_native_code().is_none()
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            for player in players {
                player.send_velocity_changes();
            }
            return;
        }
        let mut group = Self::new(world);
        for player in players {
            player.send_velocity_changes_with(Some(&mut group));
        }
        group.flush();
    }

    fn new(world: &'a World) -> Self {
        Self {
            world,
            observers: PacketObserverHint::capture(&world.server),
            motions: Vec::new(),
            viewers: FxHashMap::default(),
            scratch: Vec::new(),
        }
    }

    pub(crate) fn stage(&mut self, entity: &Entity) {
        if !std::ptr::eq(entity.world.load().as_ref(), self.world) {
            self.flush();
            entity.send_velocity_to_watchers();
            return;
        }
        let Some(tracked) = self
            .world
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
        else {
            self.flush();
            entity.send_velocity_to_watchers();
            return;
        };
        let viewers = {
            let seen = tracked
                .seen_by
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (seen.players.len() <= MAX_RECIPIENTS).then(|| seen.snapshot())
        };
        let Some(viewers) = viewers else {
            self.flush();
            entity.send_velocity_to_watchers();
            return;
        };
        let (java, bedrock) = entity.watcher_motion();
        if viewers.is_empty() {
            return;
        }
        if self.motions.len() == SOURCES || self.viewers.len() + viewers.len() > MAX_RECIPIENTS {
            self.flush();
        }
        let bit = 1u64 << self.motions.len();
        self.motions.push(Motion {
            java,
            bedrock,
            java_frames: JavaByVersion::default(),
            bedrock_frame: OnceCell::new(),
        });
        for viewer in viewers.iter() {
            let client = &viewer.client;
            // A UUID or numeric player ID could be reused on reconnect. The
            // retained Arc keeps the actual connection's address unique.
            self.viewers
                .entry(Arc::as_ptr(client).addr())
                .or_insert_with(|| Audience {
                    client: Arc::clone(client),
                    mask: 0,
                })
                .mask |= bit;
        }
    }

    pub(crate) fn before_impulse(&mut self, client: &Arc<ClientPlatform>) {
        if let Some(viewer) = self.viewers.get_mut(&Arc::as_ptr(client).addr()) {
            viewer.send(&self.motions, self.observers.as_ref(), &mut self.scratch);
        }
    }

    pub(crate) fn flush(&mut self) {
        for (_, mut viewer) in self.viewers.drain() {
            viewer.send(&self.motions, self.observers.as_ref(), &mut self.scratch);
        }
        self.motions.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{bedrock::mixed_block_session, java::JavaClient};
    use sculith_data::entity::EntityType;
    use sculith_util::{math::vector3::Vector3, version::JavaMinecraftVersion};
    use uuid::Uuid;

    #[tokio::test]
    async fn velocities_keep_each_viewers_order_across_an_impulse_and_a_full_mask()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], client) = mixed_block_session(&folder).await;
        client.set_player(bedrock.clone());
        let je = java.client.java().ok_or("missing Java client")?;
        je.set_player(java.clone());
        let actor = crate::entity::r#type::from_type(
            &EntityType::ARROW,
            Vector3::new(10.5, 100.0, 10.5),
            &world,
            Uuid::new_v4(),
        );
        let entity = actor.get_entity();
        let (tracker, _) = world.entity_tracker.register_tracker(&actor, &world);
        let bedrock_id = bedrock.gameprofile.id;
        let viewer_count = {
            let mut seen = tracker
                .seen_by
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(seen.insert(java.gameprofile.id, java.clone()));
            assert!(seen.insert(bedrock_id, bedrock.clone()));
            seen.players.len()
        };
        assert_eq!(viewer_count, 2);
        tracker.bedrock_watchers.store(1, Relaxed);
        let mut group = PlayerVelocities::new(&world);
        let mut be_bytes = client.pending_bytes.load(Relaxed);
        let mut je_bytes = je.pending_bytes.load(Relaxed);
        for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4_1] {
            je.version.store(version);
            let before = je_bytes;
            for i in 0..=SOURCES {
                let visible = !(13..30).contains(&i);
                if i == 13 || i == 30 {
                    let mut seen = tracker
                        .seen_by
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if visible {
                        assert!(seen.insert(bedrock_id, bedrock.clone()));
                    } else {
                        assert!(seen.remove(&bedrock_id).is_some());
                    }
                    tracker.bedrock_watchers.store(u32::from(visible), Relaxed);
                }
                let velocity = Vector3::new(i as f64 / 64.0, 0.5, -0.25);
                entity.velocity.store(velocity);
                group.stage(entity);
                assert_eq!(entity.last_sent_velocity.load(), velocity);
                let (j, b) = entity.watcher_motion();
                if visible {
                    be_bytes += client.serialize_packet(&b)?.len();
                }
                je_bytes += JavaClient::serialize_packet_for_version(&j, version)?.len();
                if i == 31 {
                    group.before_impulse(&bedrock.client);
                    assert_eq!(client.pending_bytes.load(Relaxed), be_bytes);
                    assert_eq!(je.pending_bytes.load(Relaxed), before);
                }
            }
            assert_eq!(group.motions.len(), 1);
            group.flush();
            assert_eq!(client.pending_bytes.load(Relaxed), be_bytes);
            assert_eq!(je.pending_bytes.load(Relaxed), je_bytes);
        }
        world.entity_tracker.remove_entity(actor.as_ref(), &world);
        je.clear_player();
        client.clear_player();
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
