//! Coalesce only the final, ordered removal notices of one command. Every
//! actor still goes through the world's discard, untracking and registry path.
use super::{
    Arc, ArrowEntity, BedrockClient, BedrockConnectionPacketSentEvent, CRemoveActor,
    CRemoveEntities, EntityBase, EntityTracker, JavaByVersion, JavaMinecraftVersion,
    PacketSentEvent, Server, SharedJavaPackets, VarInt, VarLong, Viewers, World,
    tick_phases::RemovalPhases,
};
use crate::net::PacketObserverHint;
use sculith_command::node::MAX_FORK_GROUP;
use std::cell::OnceCell;
use std::time::Instant;

impl World {
    pub(crate) fn try_kill_arrow_group(server: &Server, targets: &[Arc<dyn EntityBase>]) -> bool {
        if !(2..=MAX_FORK_GROUP).contains(&targets.len())
            || !targets
                .iter()
                .all(|t| (t.as_ref() as &dyn std::any::Any).is::<ArrowEntity>())
        {
            return false;
        }
        let world = targets[0].get_entity().world.load_full();
        let Some(native) = server.plugin_manager.try_without_native_code() else {
            return false;
        };
        if !std::ptr::eq(world.server.as_ptr(), server)
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
            || targets.iter().any(|target| {
                let base = target.get_entity();
                !std::ptr::eq(base.world.load().as_ref(), world.as_ref())
                    || !EntityTracker::has_no_actor_links(base)
            })
        {
            return false;
        }

        // Concrete, unlinked ArrowEntity uses EntityBase::kill's discard path.
        // Drain pairings at untrack time, never from a later world snapshot.
        crate::world::entity_index::prepare_group_removals(&world, targets.len());
        let mut removed = Vec::with_capacity(targets.len());
        for target in targets {
            world.remove_with_notification(
                target.get_entity(),
                |claim| {
                    claim();
                },
                |tracker| {
                    let (viewers, _) = tracker.take_removal_viewers();
                    if !viewers.players.is_empty() {
                        removed.push((tracker.entity_id, viewers));
                    }
                },
            );
        }
        drop(native);
        for group in removed.chunk_by(|(_, a), (_, b)| same_recipients(a, b)) {
            publish(&world, group);
        }
        true
    }
}

fn same_recipients(a: &Viewers, b: &Viewers) -> bool {
    // A reconnect may reuse the UUID, but never the old player's connection.
    let left: &super::PlayerMap = &a.players;
    let right: &super::PlayerMap = &b.players;
    std::ptr::eq(left, right)
        || (left.len() == right.len()
            && left.iter().all(|(id, player)| {
                right
                    .get(id)
                    .is_some_and(|other| Arc::ptr_eq(player, other))
            }))
}

// Leave room for the list and packet IDs below the default 256-byte
// compression threshold even when every entity ID occupies five bytes.
pub(super) const JAVA_REMOVAL_IDS: usize = 48;

fn java_removal_frames(ids: &[VarInt], version: JavaMinecraftVersion) -> Option<Vec<bytes::Bytes>> {
    ids.chunks(JAVA_REMOVAL_IDS)
        .map(|part| World::encode_broadcast(&CRemoveEntities::new(part), version))
        .collect()
}

fn publish(world: &World, group: &[(i32, Viewers)]) {
    let start = RemovalPhases::start();
    let players = &group[0].1.players;
    let hint = PacketObserverHint::capture(&world.server);
    let mut java = JavaByVersion::<Option<SharedJavaPackets>>::default();
    let combined = JavaByVersion::<OnceCell<Option<SharedJavaPackets>>>::default();
    for client in players.values().filter_map(|player| player.client.java()) {
        let target = client.version.load();
        let version = target.native_codec();
        if group.len() > 1
            && target.is_native()
            && let Some(batch) = combined.get(version).get_or_init(|| {
                let ids: Vec<_> = group.iter().map(|(id, _)| VarInt(*id)).collect();
                java_removal_frames(&ids, version).map(SharedJavaPackets::from)
            })
            && client.can_share_broadcast(hint.as_ref())
        {
            // The queue owns the entire batch or closes this connection.
            // Retrying with singles could issue a second removal.
            client.try_enqueue_shared_packets(batch);
            continue;
        }
        let packets = java.get_mut(version).get_or_insert_with(|| {
            // Preserve every frame for translated clients and late observers.
            let frames = group.iter().filter_map(|(id, _)| {
                World::encode_broadcast(&CRemoveEntities::new(&[VarInt(*id)]), version)
            });
            SharedJavaPackets::from(frames.collect::<Vec<_>>())
        });
        client.try_enqueue_shared_with_observer_hint(packets, hint.as_ref());
    }
    let split = start.map(|_| Instant::now());
    let mut clients = players
        .values()
        .filter_map(|player| player.client.bedrock());
    if let Some(first) = clients.next() {
        let frames: Vec<_> = group
            .iter()
            .filter_map(|(id, _)| {
                let packet = CRemoveActor::new(VarLong(i64::from(*id)));
                match first.serialize_packet(&packet) {
                    Ok(frame) => Some((*id, frame)),
                    Err(err) => {
                        tracing::error!(%err, "Could not serialize Bedrock actor removal");
                        None
                    }
                }
            })
            .collect();
        let mut deliver = BedrockClient::actor_removals(&frames, hint.as_ref());
        deliver(first);
        for client in clients {
            deliver(client);
        }
    }
    RemovalPhases::record(start, split, |totals, java, bedrock| {
        totals.tracker += java + bedrock;
        totals.java += java;
        totals.bedrock += bedrock;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_protocol::packet::MultiVersionJavaPacket;
    use sculith_protocol::ser::NetworkReadExt;
    use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[test]
    fn native_removal_lists_retain_every_id_in_command_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let ids: Vec<_> = (0..i32::try_from(MAX_FORK_GROUP)?)
            .map(|i| VarInt(i32::MAX - i))
            .collect();
        for version in [V_26_3, V_26_4, V_26_4_1] {
            for size in [1, JAVA_REMOVAL_IDS, JAVA_REMOVAL_IDS + 1, MAX_FORK_GROUP] {
                let frames = java_removal_frames(&ids[..size], version).ok_or("missing list")?;
                assert_eq!(frames.len(), size.div_ceil(JAVA_REMOVAL_IDS));
                let mut decoded = Vec::new();
                for frame in frames {
                    assert!(frame.len() < 256);
                    let mut data = frame.as_ref();
                    assert_eq!(data.get_var_int()?.0, CRemoveEntities::to_id(version));
                    let count = usize::try_from(data.get_var_int()?.0)?;
                    assert!((1..=JAVA_REMOVAL_IDS).contains(&count));
                    for _ in 0..count {
                        decoded.push(data.get_var_int()?);
                    }
                    assert!(data.is_empty());
                }
                assert_eq!(decoded, ids[..size]);
            }
        }
        Ok(())
    }
}
