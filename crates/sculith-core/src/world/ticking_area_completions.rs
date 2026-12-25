use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use sculith_protocol::bedrock::client::{CUpdateSoftEnum, SoftEnumAction};
use sculith_util::{PermissionLvl, host_static::HostStatic};
use uuid::Uuid;

use crate::net::bedrock::BedrockClient;

use super::World;

pub const ENUM_NAME: &str = "SculithTickingAreaNames";

pub struct Subscription {
    client: Weak<BedrockClient>,
    permission: PermissionLvl,
    sent: Option<(Uuid, Arc<[String]>)>,
}

pub static SUBSCRIPTIONS: HostStatic<LazyLock<Mutex<FxHashMap<usize, Subscription>>>> =
    HostStatic::new(LazyLock::new(Mutex::default));

fn key(client: &BedrockClient) -> usize {
    std::ptr::from_ref(client).addr()
}

pub fn unsubscribe(client: &BedrockClient) {
    SUBSCRIPTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key(client));
}

pub fn queue_catalog(
    client: &Arc<BedrockClient>,
    has_names: bool,
    permission: PermissionLvl,
    queue: impl FnOnce() -> bool,
) -> bool {
    let mut subscriptions = SUBSCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    if client
        .player
        .load()
        .as_deref()
        .is_some_and(|player| player.permission_lvl.load() != permission)
    {
        return false;
    }
    let queued = queue();
    if queued && has_names {
        subscriptions.retain(|_, subscription| subscription.client.strong_count() != 0);
        subscriptions.insert(
            key(client),
            Subscription {
                client: Arc::downgrade(client),
                permission,
                sent: None,
            },
        );
    } else {
        subscriptions.remove(&key(client));
    }
    queued
}

pub fn send_current(world: &World, client: &BedrockClient) {
    publish(world, std::iter::once(client));
}

pub(super) fn publish_world(world: &World) {
    let players = world.players.load();
    publish(
        world,
        players
            .iter()
            .filter_map(|player| player.client.bedrock())
            .map(Arc::as_ref),
    );
}

fn publish<'a>(world: &World, clients: impl Iterator<Item = &'a BedrockClient>) {
    // Read the names inside the same ordering guard used for catalog and world updates.
    // An older snapshot cannot be queued after a newer snapshot or after revocation.
    let mut subscriptions = SUBSCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut names: Option<Arc<[String]>> = None;
    let mut frame: Option<Bytes> = None;
    for client in clients {
        let Some(subscription) = subscriptions.get_mut(&key(client)) else {
            continue;
        };
        let connected = client.player.load();
        let Some(player) = connected.as_deref() else {
            continue;
        };
        if !std::ptr::eq(player.world().as_ref(), world)
            || player.permission_lvl.load() != subscription.permission
        {
            continue;
        }
        let names = names.get_or_insert_with(|| world.ticking_area_names().into());
        if subscription
            .sent
            .as_ref()
            .is_some_and(|(id, previous)| *id == world.uuid && previous.as_ref() == names.as_ref())
        {
            continue;
        }
        if frame.is_none() {
            let packet = CUpdateSoftEnum {
                enum_name: ENUM_NAME.to_owned(),
                values: names.to_vec(),
                action: SoftEnumAction::Set,
            };
            match client.serialize_packet(&packet) {
                Ok(data) => frame = Some(data),
                Err(error) => {
                    tracing::warn!(%error, "Could not serialize Bedrock ticking area names");
                    return;
                }
            }
        }
        if frame
            .as_ref()
            .is_some_and(|data| client.queue_translated_packet(data.clone(), Vec::new()))
        {
            subscription.sent = Some((world.uuid, names.clone()));
        }
    }
}
