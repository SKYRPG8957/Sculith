use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use bytes::Bytes;
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_protocol::bedrock::client::{CUpdateSoftEnum, SoftEnumAction};
use sculith_util::{PermissionLvl, host_static::HostStatic};
use uuid::Uuid;

use super::{Scoreboard, ScoreboardCompletion};
use crate::{
    command::argument_types::score_holder::HiddenScoreHolders, net::bedrock::BedrockClient,
    server::Server, world::World,
};

pub static SUBSCRIPTIONS: HostStatic<LazyLock<Mutex<FxHashMap<usize, Subscription>>>> =
    HostStatic::new(LazyLock::new(Mutex::default));

pub struct Subscription {
    client: Weak<BedrockClient>,
    permission: PermissionLvl,
    world: Option<Uuid>,
    names: Arc<[String]>,
}

struct Choices {
    names: Arc<[String]>,
    frame: Option<Bytes>,
}

impl Choices {
    fn new(names: impl Into<Arc<[String]>>) -> Self {
        Self {
            names: names.into(),
            frame: None,
        }
    }
}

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
    has_holders: bool,
    permission: PermissionLvl,
    queue: impl FnOnce() -> bool,
) -> bool {
    let mut subscriptions = SUBSCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let queued = queue();
    if queued && has_holders {
        subscriptions.insert(
            key(client),
            Subscription {
                client: Arc::downgrade(client),
                permission,
                world: None,
                names: Arc::default(),
            },
        );
    } else {
        subscriptions.remove(&key(client));
    }
    queued
}

fn publish(
    world: &World,
    client: &BedrockClient,
    server: &Server,
    choices: &mut Choices,
    nonblocking: bool,
) {
    let connected = client.player.load();
    let Some(player) = connected.as_deref() else {
        return;
    };
    let Some(hidden) = HiddenScoreHolders::try_for_player(player, server) else {
        return;
    };
    let mut filtered;
    let choices = if hidden.is_empty() {
        choices
    } else {
        filtered = Choices::new(
            choices
                .names
                .iter()
                .filter(|name| !hidden.contains(name))
                .cloned()
                .collect::<Vec<_>>(),
        );
        &mut filtered
    };

    let mut subscriptions = if nonblocking {
        let Ok(subscriptions) = SUBSCRIPTIONS.try_lock() else {
            return;
        };
        subscriptions
    } else {
        SUBSCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner)
    };
    let Some(subscription) = subscriptions.get_mut(&key(client)) else {
        return;
    };
    if !std::ptr::eq(player.world().as_ref(), world)
        || player.permission_lvl.load() != subscription.permission
        || (subscription.world == Some(world.uuid) && subscription.names == choices.names)
    {
        return;
    }
    if choices.frame.is_none() {
        let packet = CUpdateSoftEnum {
            enum_name: ScoreboardCompletion::Holder.name().to_owned(),
            values: choices.names.to_vec(),
            action: SoftEnumAction::Set,
        };
        match client.serialize_packet(&packet) {
            Ok(frame) => choices.frame = Some(frame),
            Err(error) => {
                tracing::warn!(%error, "Could not serialize Bedrock score holder choices");
                return;
            }
        }
    }
    if choices
        .frame
        .as_ref()
        .is_some_and(|frame| client.queue_translated_packet(frame.clone(), Vec::new()))
    {
        subscription.names = choices.names.clone();
        subscription.world = Some(world.uuid);
    }
}

pub(super) fn send_current(world: &World, scoreboard: &Scoreboard, client: &BedrockClient) {
    if !SUBSCRIPTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&key(client))
    {
        return;
    }
    if let Some(server) = world.server.upgrade() {
        let mut choices = Choices::new(
            ScoreboardCompletion::Holder
                .choices(Some(scoreboard))
                .enum_options,
        );
        publish(world, client, &server, &mut choices, false);
    }
}

/// Reads the live board so scores changed by native plugins also reach Bedrock.
pub fn refresh_score_holder_completions(server: &Server) {
    let subscribed: FxHashSet<_> = {
        let Ok(mut subscriptions) = SUBSCRIPTIONS.try_lock() else {
            return;
        };
        subscriptions.retain(|_, subscription| subscription.client.strong_count() > 0);
        subscriptions.keys().copied().collect()
    };
    if subscribed.is_empty() {
        return;
    }
    for world in server.worlds.load().iter() {
        let players = world.players.load();
        let mut clients = players
            .iter()
            .filter_map(|player| player.client.bedrock())
            .filter(|client| subscribed.contains(&key(client)))
            .peekable();
        if clients.peek().is_none() {
            continue;
        }
        let Ok(scoreboard) = world.scoreboard.try_lock() else {
            continue;
        };
        let mut choices = Choices::new(
            ScoreboardCompletion::Holder
                .choices(Some(&scoreboard))
                .enum_options,
        );
        // Serialize matching viewers once. No observers run while the board is locked.
        for client in clients {
            publish(world, client, server, &mut choices, true);
        }
    }
}
